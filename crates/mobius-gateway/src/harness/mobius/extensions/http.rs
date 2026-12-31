//! SSRF-guarded, post-quantum-preferred HTTPS client shared by Connector OAuth, MCP, and webhook provisioning.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{ACCEPT, CONTENT_TYPE, HOST, HeaderName, HeaderValue, USER_AGENT};
use hyper::{HeaderMap, Method, Request};
use hyper_util::rt::TokioIo;
use mobius::protocol::tls::external::{Compatibility, connect_tls_stream, is_loopback_host};
use tokio::net::TcpStream;
use url::{Position, Url};

use crate::{Error, Result};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_URL_BYTES: usize = 2_048;

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Validates a Connector HTTPS URL (no credentials, no fragment, non-private host outside tests).
pub(crate) fn validate_remote_url(raw: &str, allow_query: bool) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(Error::Invalid("connector URL is empty or too long".into()));
    }
    let url = Url::parse(trimmed)
        .map_err(|error| Error::Invalid(format!("invalid connector URL: {error}")))?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(Error::Invalid(
            "connector URL must not contain credentials or fragments".into(),
        ));
    }
    if !allow_query && url.query().is_some() {
        return Err(Error::Invalid(
            "connector endpoint URL must not contain query parameters".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| Error::Invalid("connector URL is missing a host".into()))?;
    let test_loopback = cfg!(test) && url.scheme() == "http" && is_loopback_host(host);
    if url.scheme() != "https" && !test_loopback {
        return Err(Error::Invalid("connector URL must use HTTPS".into()));
    }
    if !test_loopback {
        if is_loopback_host(host) {
            return Err(Error::Invalid(
                "connector URL cannot target a loopback address".into(),
            ));
        }
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
            && !is_public_ip(ip)
        {
            return Err(Error::Invalid(
                "connector URL cannot target a private or non-global IP address".into(),
            ));
        }
    }
    Ok(url)
}

/// Sends one bounded HTTP/1.1 request over verified DNS + TLS (or loopback HTTP in unit tests).
pub(crate) async fn send(
    method: Method,
    url: &Url,
    headers: &[(HeaderName, HeaderValue)],
    body: Vec<u8>,
) -> Result<HttpResponse> {
    let host = url
        .host_str()
        .ok_or_else(|| Error::Invalid("connector URL is missing a host".into()))?
        .trim_matches(['[', ']']);
    let is_https = url.scheme() == "https";
    let port = url.port_or_known_default().unwrap_or(443);
    let test_loopback = cfg!(test) && !is_https && is_loopback_host(host);
    if !is_https && !test_loopback {
        return Err(Error::Invalid("connector URL must use HTTPS".into()));
    }
    let addr = resolve_verified_addr(host, port, test_loopback).await?;
    let host_header = match url.port() {
        Some(explicit) => format!("{host}:{explicit}"),
        None => host.to_owned(),
    };
    let target = &url[Position::BeforePath..];
    let target = if target.is_empty() { "/" } else { target };
    let mut builder = Request::builder()
        .method(method)
        .uri(target)
        .header(HOST, host_header)
        .header(USER_AGENT, "mobius-gateway")
        .header(ACCEPT, "application/json, text/event-stream");
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let request = builder
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| Error::Internal(format!("build connector HTTP request: {error}")))?;

    tokio::time::timeout(REQUEST_TIMEOUT, async move {
        let tcp = TcpStream::connect(addr).await.map_err(|error| {
            Error::Internal(format!("connector connection to `{host}` failed: {error}"))
        })?;
        if is_https {
            let tls = connect_tls_stream(host, tcp, Compatibility::ConventionalPublic)
                .await
                .map_err(|error| {
                    Error::Internal(format!(
                        "connector TLS handshake to `{host}` failed: {error}"
                    ))
                })?;
            drive_http1(TokioIo::new(tls), request).await
        } else {
            drive_http1(TokioIo::new(tcp), request).await
        }
    })
    .await
    .map_err(|_elapsed| Error::Internal("connector HTTP request timed out".into()))?
}

/// Convenience helper for sending a JSON request body.
pub(crate) async fn send_json(
    method: Method,
    url: &Url,
    extra_headers: &[(HeaderName, HeaderValue)],
    payload: &serde_json::Value,
) -> Result<HttpResponse> {
    let body = serde_json::to_vec(payload)?;
    let mut headers = Vec::with_capacity(extra_headers.len() + 1);
    headers.push((CONTENT_TYPE, HeaderValue::from_static("application/json")));
    for (name, value) in extra_headers {
        headers.push((
            HeaderName::from_bytes(name.as_str().as_bytes())
                .map_err(|error| Error::Invalid(format!("invalid header name: {error}")))?,
            HeaderValue::from_bytes(value.as_bytes())
                .map_err(|error| Error::Invalid(format!("invalid header value: {error}")))?,
        ));
    }
    send(method, url, &headers, body).await
}

async fn drive_http1<IO>(io: IO, request: Request<Full<Bytes>>) -> Result<HttpResponse>
where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|error| Error::Internal(format!("connector HTTP handshake failed: {error}")))?;
    let driver = tokio::spawn(async move {
        drop(connection.await);
    });
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| Error::Internal(format!("connector HTTP request failed: {error}")))?;
    let status = response.status().as_u16();
    let headers = response.headers().to_owned();
    let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|error| {
            Error::Internal(format!(
                "connector response exceeded limit or failed: {error}"
            ))
        })?;
    driver.abort();
    Ok(HttpResponse {
        status,
        headers,
        body: collected.to_bytes().to_vec(),
    })
}

async fn resolve_verified_addr(host: &str, port: u16, allow_loopback: bool) -> Result<SocketAddr> {
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| Error::Invalid(format!("could not resolve `{host}`: {error}")))?
        .collect();
    let Some(&first) = resolved.first() else {
        return Err(Error::Invalid(format!("`{host}` resolved to no addresses")));
    };
    for addr in &resolved {
        if !allow_loopback && !is_public_ip(addr.ip()) {
            return Err(Error::Invalid(format!(
                "connector host `{host}` resolved to a non-public IP address"
            )));
        }
    }
    Ok(first)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let shared_cgnat = a == 100 && (64..=127).contains(&b);
    let benchmark = a == 198 && (b == 18 || b == 19);
    let reserved = a >= 240;
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !shared_cgnat
        && !benchmark
        && !reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_v4(mapped);
    }
    let first = ip.segments()[0];
    let unique_local = (first & 0xfe00) == 0xfc00;
    let link_local = (first & 0xffc0) == 0xfe80;
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !unique_local && !link_local
}

/// Redacts any known secret values from an external error string before surfacing it.
pub(crate) fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| s.len() >= 6) {
        Some(secret) => text.replace(secret, "[redacted]"),
        None => text.to_owned(),
    }
}
