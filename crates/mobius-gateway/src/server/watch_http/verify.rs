use crate::auth::credential_matches;
use crate::bots::watches::Receiver;
use crate::wire::{ReceiverAuth, ReceiverField, SignedContent, WebhookReceiverConfig};
use base64::engine::general_purpose::STANDARD;
use hmac::Hmac;
use hyper::HeaderMap;
use serde_json::Value;
use sha2::Sha256;
use url::form_urlencoded;

pub(super) fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

pub(super) fn parameter(query: &str, name: &str) -> Option<String> {
    let mut values = form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key == name);
    let value = values.next()?.1.into_owned();
    values.next().is_none().then_some(value)
}

pub(super) fn field<'a>(
    source: &ReceiverField,
    headers: &'a HeaderMap,
    data: &'a Value,
) -> Option<&'a str> {
    match source {
        ReceiverField::Header(name) => header(headers, name),
        ReceiverField::Pointer(path) => data.pointer(path)?.as_str(),
    }
}

pub(super) fn valid(config: &WebhookReceiverConfig) -> bool {
    use hyper::header::HeaderName;
    let name = |s: &str| HeaderName::from_bytes(s.as_bytes()).is_ok();
    let path = |s: &str| s.starts_with('/') && s.len() <= 256;
    let source = |v: &ReceiverField| match v {
        ReceiverField::Header(h) => name(h),
        ReceiverField::Pointer(p) => path(p),
    };
    let auth = match &config.auth {
        ReceiverAuth::Bearer => true,
        ReceiverAuth::StaticHeader { header } => name(header),
        ReceiverAuth::QueryToken { parameter } => !parameter.is_empty() && parameter.len() <= 128,
        ReceiverAuth::HmacSha256 {
            header,
            prefix,
            content,
            timestamp_header,
            timestamp_pointer_ms,
            window_seconds,
            ..
        } => {
            name(header)
                && prefix.len() <= 32
                && timestamp_header.as_deref().is_none_or(name)
                && timestamp_pointer_ms.as_deref().is_none_or(path)
                && window_seconds.is_none_or(|v| (1..=3600).contains(&v))
                && match content {
                    SignedContent::Body => {
                        timestamp_header.is_none()
                            && (window_seconds.is_some() == timestamp_pointer_ms.is_some())
                    }
                    SignedContent::TimestampEnvelope => {
                        window_seconds.is_some()
                            && timestamp_header.is_none()
                            && timestamp_pointer_ms.is_none()
                    }
                    SignedContent::VersionTimestampBody => {
                        window_seconds.is_some()
                            && timestamp_pointer_ms.is_none()
                            && timestamp_header.is_some()
                            && prefix.ends_with('=')
                    }
                    SignedContent::IdTimestampBody => {
                        window_seconds.is_some()
                            && timestamp_pointer_ms.is_none()
                            && timestamp_header.is_some()
                            && matches!(config.delivery_id, Some(ReceiverField::Header(_)))
                    }
                }
        }
    };
    auth && config.delivery_id.as_ref().is_none_or(source)
        && config.event_type.as_ref().is_none_or(source)
        && config.events.len() <= 32
        && config.events.iter().all(|s| s.len() <= 128)
        && config.matches.len() <= 32
        && config
            .matches
            .iter()
            .all(|(p, v)| path(p) && !v.is_array() && !v.is_object())
        && config.fields.len() <= 32
        && config
            .fields
            .iter()
            .all(|(k, p)| !k.is_empty() && k.len() <= 128 && path(p))
        && config
            .challenge
            .as_ref()
            .is_none_or(|challenge| match challenge {
                crate::wire::ReceiverChallenge::Json {
                    type_field,
                    challenge_field,
                    ..
                } => !type_field.is_empty() && !challenge_field.is_empty(),
                crate::wire::ReceiverChallenge::Query {
                    parameter,
                    required,
                } => !parameter.is_empty() && !required.is_empty() && required.len() <= 8,
            })
}

pub(super) fn authenticated(
    receiver: &Receiver,
    headers: &HeaderMap,
    query: &str,
    body: &[u8],
    now: i64,
) -> bool {
    let token =
        |value: Option<&str>| value.is_some_and(|s| credential_matches(s, &receiver.digest));
    match &receiver.config.auth {
        ReceiverAuth::Bearer => {
            token(header(headers, "authorization").and_then(|s| s.strip_prefix("Bearer ")))
        }
        ReceiverAuth::StaticHeader { header: name } => token(header(headers, name)),
        ReceiverAuth::QueryToken { parameter: name } => token(parameter(query, name).as_deref()),
        ReceiverAuth::HmacSha256 { .. } => signature(receiver, headers, body, now).unwrap_or(false),
    }
}

fn signature(receiver: &Receiver, headers: &HeaderMap, body: &[u8], now: i64) -> Option<bool> {
    use base64::Engine as _;
    use hmac::Mac as _;
    use subtle::ConstantTimeEq as _;
    let ReceiverAuth::HmacSha256 {
        header: name,
        prefix,
        content,
        base64,
        timestamp_header,
        timestamp_pointer_ms,
        window_seconds,
    } = &receiver.config.auth
    else {
        return None;
    };
    let value = header(headers, name)?;
    let secret = receiver.signing_key.as_deref()?;
    let decoded;
    let key = if matches!(content, SignedContent::IdTimestampBody) {
        decoded = STANDARD
            .decode(secret.strip_prefix("whsec_").unwrap_or(secret))
            .ok()?;
        decoded.as_slice()
    } else {
        secret.as_bytes()
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    let mut timestamp = timestamp_header.as_ref().and_then(|h| header(headers, h));
    let candidates: Vec<_> = match content {
        SignedContent::TimestampEnvelope => {
            let mut timestamps = value.split(',').filter_map(|s| s.trim().strip_prefix("t="));
            timestamp = Some(timestamps.next()?);
            if timestamps.next().is_some() {
                return None;
            }
            mac.update(timestamp?.as_bytes());
            mac.update(b".");
            value
                .split(',')
                .filter_map(|s| s.trim().strip_prefix("v1="))
                .collect()
        }
        SignedContent::VersionTimestampBody => {
            mac.update(prefix.strip_suffix('=')?.as_bytes());
            mac.update(b":");
            mac.update(timestamp?.as_bytes());
            mac.update(b":");
            vec![value.strip_prefix(prefix)?]
        }
        SignedContent::IdTimestampBody => {
            let ReceiverField::Header(id) = receiver.config.delivery_id.as_ref()? else {
                return None;
            };
            mac.update(header(headers, id)?.as_bytes());
            mac.update(b".");
            mac.update(timestamp?.as_bytes());
            mac.update(b".");
            value
                .split_ascii_whitespace()
                .filter_map(|s| s.strip_prefix(prefix))
                .collect()
        }
        SignedContent::Body => vec![value.strip_prefix(prefix)?],
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    let matched = candidates.iter().any(|s| {
        let bytes = if *base64 {
            STANDARD.decode(s).ok()
        } else {
            if s.len() != 64 || !s.is_ascii() {
                return false;
            }
            s.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
                .collect::<Option<Vec<_>>>()
        };
        bytes.is_some_and(|b| bool::from(expected.as_slice().ct_eq(&b)))
    });
    if !matched {
        return Some(false);
    }
    if let Some(window) = window_seconds {
        let stamp = if let Some(pointer) = timestamp_pointer_ms {
            serde_json::from_slice::<Value>(body)
                .ok()?
                .pointer(pointer)?
                .as_i64()?
                .div_euclid(1000)
        } else {
            timestamp?.parse().ok()?
        };
        return Some(now.abs_diff(stamp) <= u64::from(*window));
    }
    Some(true)
}
