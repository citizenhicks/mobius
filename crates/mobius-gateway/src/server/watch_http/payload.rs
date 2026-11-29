//! Redaction, projection, and bounded previews shared by HTTP and local senders.
use crate::wire::WebhookReceiverConfig;
use serde_json::{Map, Value, json};

pub(super) const CONTEXT_LIMIT: usize = 12 * 1024;

pub(super) fn project(cfg: &WebhookReceiverConfig, data: Value) -> Value {
    let mut data = data;
    redact(&mut data);
    let unprojected = cfg.fields.is_empty();
    let value = if unprojected {
        data
    } else {
        Value::Object(
            cfg.fields
                .iter()
                .filter_map(|(label, p)| data.pointer(p).map(|v| (label.to_owned(), v.to_owned())))
                .collect(),
        )
    };
    compact_for_context(value, CONTEXT_LIMIT, unprojected)
}

fn redact(data: &mut Value) {
    match data {
        Value::Object(map) => {
            for (k, v) in map {
                let key = k.to_ascii_lowercase();
                if [
                    "secret",
                    "token",
                    "password",
                    "authorization",
                    "api_key",
                    "apikey",
                    "cookie",
                    "signature",
                    "private_key",
                ]
                .iter()
                .any(|p| key.contains(p))
                {
                    *v = Value::String("[redacted]".into());
                } else {
                    redact(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item);
            }
        }
        _ => {}
    }
}
const PREVIEW_LIMIT: usize = 2048;

fn ends_with_ignore_ascii_case(text: &str, suffix: &str) -> bool {
    text.len()
        .checked_sub(suffix.len())
        .and_then(|start| text.as_bytes().get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix.as_bytes()))
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn is_human_url_key(key: &str) -> bool {
    [
        "html_url",
        "web_url",
        "public_url",
        "permalink_url",
        "target_url",
        "compare_url",
    ]
    .iter()
    .any(|allowed| key.eq_ignore_ascii_case(allowed))
}

fn is_noise_entry(key: &str, value: &Value) -> bool {
    if value.is_null()
        || matches!(value, Value::Array(items) if items.is_empty())
        || matches!(value, Value::Object(map) if map.is_empty())
    {
        return true;
    }
    if key.eq_ignore_ascii_case("node_id") || key.eq_ignore_ascii_case("gravatar_id") {
        return true;
    }
    if ends_with_ignore_ascii_case(key, "_url") && !is_human_url_key(key) {
        return true;
    }
    value.as_str().is_some_and(|s| {
        (s.starts_with("https://") || s.starts_with("http://")) && s.contains("{/")
    })
}

fn is_low_signal_nested_entry(key: &str, value: &Value) -> bool {
    matches!(value, Value::Bool(_))
        || starts_with_ignore_ascii_case(key, "allow_")
        || starts_with_ignore_ascii_case(key, "has_")
        || ends_with_ignore_ascii_case(key, "_count")
        || ends_with_ignore_ascii_case(key, "_at")
        || key.eq_ignore_ascii_case("permissions")
        || key.eq_ignore_ascii_case("reactions")
        || key.eq_ignore_ascii_case("closed_by")
        || key.eq_ignore_ascii_case("sub_issues_summary")
        || (ends_with_ignore_ascii_case(key, "_id") && !key.eq_ignore_ascii_case("hook_id"))
}

fn truncate_string(text: &mut String, max_chars: usize) {
    if let Some((idx, _)) = text.char_indices().nth(max_chars) {
        text.truncate(idx);
        text.push('…');
    }
}

fn compact_in_place(
    value: &mut Value,
    strip_noise: bool,
    max_str_chars: Option<usize>,
    max_array_len: Option<usize>,
    depth: usize,
    max_depth: usize,
) {
    match value {
        Value::String(text) => {
            if let Some(limit) = max_str_chars {
                truncate_string(text, limit);
            }
        }
        Value::Array(items) => {
            if depth >= max_depth {
                *value = Value::String(format!("[{} items]", items.len()));
                return;
            }
            if let Some(limit) = max_array_len {
                items.truncate(limit);
            }
            for item in items.iter_mut() {
                compact_in_place(
                    item,
                    strip_noise,
                    max_str_chars,
                    max_array_len,
                    depth + 1,
                    max_depth,
                );
            }
            if strip_noise {
                items.retain(|item| {
                    !item.is_null()
                        && !matches!(item, Value::Array(v) if v.is_empty())
                        && !matches!(item, Value::Object(m) if m.is_empty())
                });
            }
        }
        Value::Object(map) => {
            if depth >= max_depth {
                *value = Value::String(format!("{{{} fields}}", map.len()));
                return;
            }
            if strip_noise {
                map.retain(|k, v| !is_noise_entry(k, v));
            }
            for child in map.values_mut() {
                compact_in_place(
                    child,
                    strip_noise,
                    max_str_chars,
                    max_array_len,
                    depth + 1,
                    max_depth,
                );
            }
            if strip_noise {
                map.retain(|k, v| !is_noise_entry(k, v));
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Bounds a webhook payload to `limit` bytes by stripping boilerplate noise and trimming long
/// fields before falling back to a truncated field index.
fn compact_for_context(mut value: Value, limit: usize, strip_noise: bool) -> Value {
    if value.to_string().len() <= limit {
        return value;
    }
    if strip_noise {
        compact_in_place(&mut value, true, None, None, 0, 16);
        if value.to_string().len() <= limit {
            return value;
        }
    }
    compact_in_place(&mut value, strip_noise, Some(1024), Some(8), 0, 6);
    if value.to_string().len() <= limit {
        return value;
    }
    compact_in_place(&mut value, strip_noise, Some(256), Some(3), 0, 4);
    if value.to_string().len() <= limit {
        return value;
    }
    field_index(&value, limit)
}

fn field_index(value: &Value, limit: usize) -> Value {
    let fields = value.as_object().map(|m| {
        m.keys()
            .take(24)
            .map(|k| k.chars().take(48).collect::<String>())
            .collect::<Vec<_>>()
    });
    let index = json!({"truncated": true, "available_fields": fields});
    if index.to_string().len() <= limit {
        index
    } else {
        json!({"truncated": true})
    }
}

fn summarize_preview(
    value: &Value,
    depth: usize,
    max_depth: usize,
    max_str_chars: usize,
    max_array_len: usize,
    high_signal_only: bool,
) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Bool(b) => Value::Bool(*b),
        Value::Number(n) => Value::Number(n.to_owned()),
        Value::String(text) => {
            let mut out = String::new();
            let mut chars = text.chars();
            for ch in chars.by_ref().take(max_str_chars) {
                out.push(ch);
            }
            if chars.next().is_some() {
                out.push('…');
            }
            Value::String(out)
        }
        Value::Array(items) => {
            if depth >= max_depth {
                return Value::String(format!("[{} items]", items.len()));
            }
            Value::Array(
                items
                    .iter()
                    .take(max_array_len)
                    .map(|item| {
                        summarize_preview(
                            item,
                            depth + 1,
                            max_depth,
                            max_str_chars,
                            max_array_len,
                            high_signal_only,
                        )
                    })
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth >= max_depth {
                return Value::String(format!("{{{} fields}}", map.len()));
            }
            let mut out = Map::new();
            for (k, v) in map {
                if is_noise_entry(k, v) {
                    continue;
                }
                if high_signal_only && depth >= 1 && is_low_signal_nested_entry(k, v) {
                    continue;
                }
                let child = summarize_preview(
                    v,
                    depth + 1,
                    max_depth,
                    max_str_chars,
                    max_array_len,
                    high_signal_only,
                );
                if !is_noise_entry(k, &child) {
                    out.insert(k.to_owned(), child);
                }
            }
            Value::Object(out)
        }
    }
}

pub(super) fn preview(value: &Value) -> String {
    let text = value.to_string();
    if text.len() <= PREVIEW_LIMIT {
        return text;
    }
    let compact = summarize_preview(value, 0, 3, 160, 3, false).to_string();
    if compact.len() <= PREVIEW_LIMIT {
        return compact;
    }
    let high_signal = summarize_preview(value, 0, 3, 120, 2, true).to_string();
    if high_signal.len() <= PREVIEW_LIMIT {
        return high_signal;
    }
    field_index(value, PREVIEW_LIMIT).to_string()
}
