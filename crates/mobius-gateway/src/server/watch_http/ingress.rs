//! The single HTTP ingress on the gateway listener.
use super::payload::{preview, project};
use super::verify;
use crate::bots::BotStore;
use crate::bots::watches::{Receipt, Receiver, payload_digest};
use crate::server::transport::ConnectionContext;
use crate::wire::{
    ReceiverAuth, ReceiverChallenge, ReceiverPreset, WatchSample, WebhookReceiverConfig,
};
use crate::{Error, Result};
use chrono::Utc;
use http_body_util::{Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, LazyLock};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;

const RAW_LIMIT: usize = 512 * 1024;

#[derive(Deserialize)]
struct Templates {
    preset: Vec<ReceiverPreset>,
}
pub(in crate::server) fn presets(https: bool) -> Result<&'static [ReceiverPreset]> {
    static LIST: LazyLock<std::result::Result<Templates, toml::de::Error>> = LazyLock::new(|| {
        let mut templates: Templates = toml::from_str(include_str!("presets.toml"))?;
        for preset in &mut templates.preset {
            if let Some(config) = &mut preset.config {
                config.secret_source = preset.secret_source;
            }
        }
        templates
            .preset
            .sort_by_key(|preset| preset.config.is_none());
        Ok(templates)
    });
    LIST.as_ref()
        .map(|catalog| {
            let start = if https {
                0
            } else {
                catalog
                    .preset
                    .partition_point(|preset| preset.config.is_some())
            };
            catalog.preset.get(start..).unwrap_or_default()
        })
        .map_err(|err| Error::Internal(err.to_string()))
}
pub(in crate::server) fn valid(config: &WebhookReceiverConfig) -> bool {
    verify::valid(config)
}

type Reply = Response<Full<Bytes>>;
fn empty(code: StatusCode) -> Reply {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = code;
    response
}
fn body(value: String, json: bool) -> Reply {
    let mut response = Response::new(Full::new(Bytes::from(value)));
    response.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static(if json {
            "application/json"
        } else {
            "text/plain"
        }),
    );
    response
}
pub(in crate::server) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    connection: &ConnectionContext,
    deadline: Instant,
    hostname: Option<&str>,
) -> Result<()> {
    let service = service_fn(|request| async {
        let reply = receive(request, connection, hostname)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    "watch admission failed: {}",
                    crate::server::connection_diagnostic(&error)
                );
                empty(StatusCode::INTERNAL_SERVER_ERROR)
            });
        Ok::<_, Infallible>(reply)
    });
    let served = http1::Builder::new()
        .keep_alive(false)
        .max_headers(96)
        .max_buf_size(32768)
        .serve_connection(TokioIo::new(stream), service);
    tokio::time::timeout_at(deadline, served)
        .await
        .map_err(|_deadline| Error::Unauthorized)?
        .map_err(|_http| Error::Protocol("incomplete HTTP request".into()))
}

async fn receive(
    request: Request<Incoming>,
    connection: &ConnectionContext,
    hostname: Option<&str>,
) -> Result<Reply> {
    use http_body_util::BodyExt as _;
    let (head, incoming) = request.into_parts();
    let Some(path) = head.uri.path().strip_prefix("/hooks/") else {
        return Ok(empty(StatusCode::NOT_FOUND));
    };
    let id = path.strip_suffix("/test").unwrap_or(path);
    let test = id != path;
    if uuid::Uuid::try_parse(id).is_err()
        || head.headers.contains_key("origin")
        || hostname.is_some_and(|name| {
            !verify::header(&head.headers, "host")
                .and_then(|h| h.parse::<hyper::http::uri::Authority>().ok())
                .is_some_and(|h| h.host().eq_ignore_ascii_case(name))
        })
    {
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    if head.method != Method::POST && head.method != Method::GET {
        return Ok(empty(StatusCode::METHOD_NOT_ALLOWED));
    }
    let bots = Arc::clone(&connection.shared.bots);
    let lookup = Arc::clone(&bots);
    let receiver_id = id.to_owned();
    let routine_receiver = tokio::task::spawn_blocking(move || {
        lookup
            .storage
            .receiver(&receiver_id, Utc::now().timestamp())
    })
    .await
    .map_err(|e| Error::Internal(e.to_string()))??;
    let (connector_target, receiver) = match routine_receiver {
        Some(receiver) => (None, receiver),
        None => match connection.shared.host.connector_receiver(id).await {
            Some((cid, trigger_id, receiver)) => (Some((cid, trigger_id)), receiver),
            None => return Ok(empty(StatusCode::NOT_FOUND)),
        },
    };
    let now = Utc::now().timestamp();
    let query = head.uri.query().unwrap_or_default();
    let hmac = matches!(receiver.config.auth, ReceiverAuth::HmacSha256 { .. });
    if !hmac && !verify::authenticated(&receiver, &head.headers, query, &[], now) {
        return auth_failure(bots, id.to_owned(), now).await;
    }
    if head.headers.contains_key("content-length") && head.headers.contains_key("transfer-encoding")
    {
        return Ok(empty(StatusCode::BAD_REQUEST));
    }
    if verify::header(&head.headers, "content-length")
        .and_then(|s| s.parse::<u64>().ok())
        .is_some_and(|n| n > RAW_LIMIT as u64)
    {
        return Ok(empty(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let raw = match Limited::new(incoming, RAW_LIMIT).collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) if e.is::<LengthLimitError>() => {
            return Ok(empty(StatusCode::PAYLOAD_TOO_LARGE));
        }
        Err(_) => return Ok(empty(StatusCode::BAD_REQUEST)),
    };
    if hmac && !verify::authenticated(&receiver, &head.headers, query, &raw, now) {
        return auth_failure(bots, id.to_owned(), now).await;
    }
    if test {
        return Ok(empty(StatusCode::NO_CONTENT));
    }
    if head.method == Method::GET {
        if let Some(ReceiverChallenge::Query {
            parameter,
            required,
        }) = &receiver.config.challenge
            && required
                .iter()
                .all(|(k, v)| verify::parameter(query, k).as_ref() == Some(v))
            && let Some(value) = verify::parameter(query, parameter).filter(|s| s.len() <= 1024)
        {
            return Ok(body(value, false));
        }
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    let data = match normalize(&head.headers, &raw) {
        Ok(data) => data,
        Err(code) => return Ok(empty(code)),
    };
    if let Some(ReceiverChallenge::Json {
        type_field,
        type_value,
        challenge_field,
    }) = &receiver.config.challenge
        && data.get(type_field).and_then(Value::as_str) == Some(type_value.as_str())
    {
        return Ok(
            match data
                .get(challenge_field)
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 1024)
            {
                Some(challenge) => body(json!({"challenge":challenge}).to_string(), true),
                None => empty(StatusCode::BAD_REQUEST),
            },
        );
    }
    let cfg = &receiver.config;
    let event_name = cfg
        .event_type
        .as_ref()
        .and_then(|s| verify::field(s, &head.headers, &data))
        .unwrap_or("webhook");
    if event_name.len() > 256 {
        return Ok(empty(StatusCode::BAD_REQUEST));
    }
    let key = match cfg.delivery_id.as_ref() {
        Some(source) => verify::field(source, &head.headers, &data),
        None => verify::header(&head.headers, "idempotency-key"),
    };
    if (cfg.delivery_id.is_some() && key.is_none())
        || key.is_some_and(|s| {
            s.is_empty() || s.len() > 256 || !s.bytes().all(|b| b.is_ascii_graphic())
        })
        || (cfg.delivery_id.is_none()
            && head.headers.contains_key("idempotency-key")
            && key.is_none())
    {
        return Ok(empty(StatusCode::BAD_REQUEST));
    }
    let key = key.map(str::to_owned);
    let headers_summary = verify::header(&head.headers, "content-type")
        .and_then(|header| header.split(';').next())
        .filter(|_| receiver.is_draft)
        .map(|mime| format!("{mime} · {} bytes", raw.len()));
    let sample = WatchSample {
        setup_id: id.to_owned(),
        event_name: event_name.to_owned(),
        received_at: now,
        headers_summary,
        preview: String::new(),
        matched: false,
    };
    // Keep JSON compaction and the SQLite transaction off the connection runtime.
    let result = if let Some((connector_id, trigger_id)) = connector_target {
        let matched = receiver.config.events.is_empty()
            || receiver
                .config
                .events
                .iter()
                .any(|allowed| allowed == event_name);
        if matched {
            let bot_ids: Vec<Arc<str>> =
                bots.bots()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|bot| {
                        bot.config.config.mobius().is_some_and(|composition| {
                            composition.extensions.contains(&*connector_id)
                        })
                    })
                    .map(|bot| bot.id)
                    .collect();
            let event_name_owned = event_name.to_owned();
            tokio::task::spawn_blocking(move || {
                let mut data = data;
                data.sort_all_objects();
                let fingerprint = payload_digest(&data)?;
                bots.storage.admit_connector_event(
                    &connector_id,
                    &trigger_id,
                    &bot_ids,
                    &event_name_owned,
                    key.as_deref(),
                    fingerprint,
                    data,
                    now,
                )
            })
            .await
            .map_err(|e| Error::Internal(e.to_string()))??
        } else {
            Receipt::Filtered
        }
    } else {
        tokio::task::spawn_blocking(move || {
            accept_delivery(&bots, &receiver, key.as_deref(), data, sample)
        })
        .await
        .map_err(|e| Error::Internal(e.to_string()))??
    };
    Ok(match result {
        Receipt::Filtered => body(r#"{"ignored":true}"#.to_owned(), true),
        Receipt::Accepted | Receipt::Duplicate => empty(StatusCode::OK),
        Receipt::Unknown => empty(StatusCode::NOT_FOUND),
        Receipt::Conflict => empty(StatusCode::CONFLICT),
        Receipt::Limited => empty(StatusCode::TOO_MANY_REQUESTS),
        Receipt::Busy => empty(StatusCode::SERVICE_UNAVAILABLE),
    })
}

async fn auth_failure(bots: Arc<BotStore>, id: String, now: i64) -> Result<Reply> {
    tokio::task::spawn_blocking(move || bots.storage.auth_failed(&id, now))
        .await
        .map_err(|e| Error::Internal(e.to_string()))??;
    Ok(empty(StatusCode::NOT_FOUND))
}
fn normalize(headers: &HeaderMap, raw: &[u8]) -> std::result::Result<Value, StatusCode> {
    let mime = verify::header(headers, "content-type")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime == "application/json" || mime.starts_with("application/") && mime.ends_with("+json") {
        return serde_json::from_slice(raw).map_err(|_invalid| StatusCode::BAD_REQUEST);
    }
    if mime == "application/x-www-form-urlencoded" {
        let mut form = serde_json::Map::new();
        for (k, v) in url::form_urlencoded::parse(raw) {
            if form
                .insert(k.into_owned(), Value::String(v.into_owned()))
                .is_some()
            {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
        if let Some(s) = form.get("payload").and_then(Value::as_str) {
            return serde_json::from_str(s).map_err(|_invalid| StatusCode::BAD_REQUEST);
        }
        return Ok(Value::Object(form));
    }
    if matches!(mime.as_str(), "text/plain" | "text/xml" | "application/xml")
        || mime.ends_with("+xml")
    {
        return Ok(
            json!({"content_type":mime,"body":std::str::from_utf8(raw).map_err(|_invalid|StatusCode::BAD_REQUEST)?}),
        );
    }
    Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
}
pub(in crate::server) fn emit(
    bots: &BotStore,
    id: &str,
    bot: &str,
    name: &str,
    data: Value,
    key: &str,
) -> Result<()> {
    let now = Utc::now().timestamp();
    if key.is_empty() || key.len() > 256 {
        return Err(Error::Invalid(
            "Unknown watch receiver or invalid delivery key".into(),
        ));
    }
    let receiver = bots.storage.local_receiver(id, bot, name, now)?;
    let config = &receiver.config;
    let headers = HeaderMap::new();
    let event = config
        .event_type
        .as_ref()
        .and_then(|source| verify::field(source, &headers, &data))
        .unwrap_or(name)
        .to_owned();
    if event.len() > 256 {
        return Err(Error::Invalid("Event name exceeds 256 bytes".into()));
    }
    let sample = WatchSample {
        setup_id: id.to_owned(),
        event_name: event,
        headers_summary: None,
        preview: String::new(),
        received_at: now,
        matched: false,
    };
    let result = accept_delivery(bots, &receiver, Some(key), data, sample)?;
    if !matches!(
        result,
        Receipt::Accepted | Receipt::Filtered | Receipt::Duplicate
    ) {
        return Err(Error::Invalid(format!("Watch delivery failed: {result:?}")));
    }
    Ok(())
}

fn accept_delivery(
    bots: &BotStore,
    receiver: &Receiver,
    key: Option<&str>,
    mut data: Value,
    mut sample: WatchSample,
) -> Result<Receipt> {
    let config = &receiver.config;
    sample.matched = (config.events.is_empty() || config.events.contains(&sample.event_name))
        && config
            .matches
            .iter()
            .all(|(path, value)| data.pointer(path) == Some(value));
    // Only a draft has an inspector. A draft may become saved during receipt processing,
    // but a saved receiver cannot become a draft with the same identity.
    let keep_data = sample.matched || receiver.is_draft;
    if keep_data {
        data.sort_all_objects();
    }
    let fingerprint = if sample.matched && key.is_some() {
        payload_digest(&data)?
    } else {
        [0; 32]
    };
    let projected = if keep_data {
        project(config, data)
    } else {
        Value::Null
    };
    if receiver.is_draft {
        sample.preview = preview(&projected);
    }
    bots.storage
        .accept_verified(receiver, key, fingerprint, projected, sample)
}
