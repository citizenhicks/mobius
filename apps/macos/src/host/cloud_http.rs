//! Account HTTP runs on the shared Tokio runtime with the external TLS policy.

use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;
use std::time::Duration;

use mobius::protocol::tls::external::TrustRoots;
use reqwest::redirect::Policy;
use reqwest::{Client, Method, Url};
use serde::Deserialize;
use tokio::task::AbortHandle;

#[derive(Deserialize)]
struct Request {
    url: String,
    method: String,
    authorization: Option<String>,
    body: Option<String>,
    timeout: u64,
}

const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum CloudHttpError {
    Transport = -1,
    Oversized = -2,
}

/// A Cloud answer as Swift receives it.
#[derive(Debug, PartialEq, Eq)]
struct Reply {
    status: i32,
    /// `Retry-After` in whole seconds; 0 when the answer carries none.
    retry_after: u32,
    body: Vec<u8>,
}

async fn exchange(request: Request) -> Result<Reply, CloudHttpError> {
    let method = Method::from_bytes(request.method.as_bytes()).map_err(|error| {
        tracing::debug!(%error, "invalid cloud HTTP method");
        CloudHttpError::Transport
    })?;
    let url = Url::parse(&request.url).map_err(|error| {
        tracing::debug!(%error, "invalid cloud HTTP URL");
        CloudHttpError::Transport
    })?;
    let mut http = client(&url)
        .ok_or(CloudHttpError::Transport)?
        .request(method, url)
        .timeout(Duration::from_secs(request.timeout))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(authorization) = request.authorization {
        let mut value = reqwest::header::HeaderValue::try_from(authorization).map_err(|error| {
            tracing::debug!(%error, "invalid cloud authorization header");
            CloudHttpError::Transport
        })?;
        value.set_sensitive(true);
        http = http.header(reqwest::header::AUTHORIZATION, value);
    }
    if let Some(body) = request.body {
        http = http
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    let response = http.send().await.map_err(|error| {
        tracing::debug!(error = %error.without_url(), "cloud HTTP request failed");
        CloudHttpError::Transport
    })?;
    read_response(response).await
}

async fn read_response(mut response: reqwest::Response) -> Result<Reply, CloudHttpError> {
    let retry_after: u32 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|seconds| seconds.trim().parse().ok())
        .unwrap_or(0);
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return Err(CloudHttpError::Oversized);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::debug!(error = %error.without_url(), "cloud HTTP body read failed");
        CloudHttpError::Transport
    })? {
        if chunk.len() > MAX_RESPONSE - data.len() {
            return Err(CloudHttpError::Oversized);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(Reply {
        status: i32::from(response.status().as_u16()),
        retry_after,
        body: data,
    })
}

/// The shipped account API and per-account relays authenticate with public CAs.
pub(super) fn bundled_origin(url: &Url) -> bool {
    service_origin(url, option_env!("MOBIUS_NIGHTLY_DESKTOP").is_some())
}

fn service_origin(url: &Url, nightly: bool) -> bool {
    let (api, relay_suffix) = if nightly {
        (
            "mobius-nightly.thinkingsand.dev",
            "-gwnightly.thinkingsand.dev",
        )
    } else {
        ("mobius-prod.thinkingsand.dev", "-gwprod.thinkingsand.dev")
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if url.port_or_known_default() != Some(443) {
        return false;
    }
    match url.scheme() {
        "https" => host == api,
        "wss" => host
            .strip_prefix("mobius-")
            .and_then(|s| s.strip_suffix(relay_suffix))
            .is_some_and(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit())),
        _ => false,
    }
}

fn client(url: &Url) -> Option<&'static Client> {
    static CUSTOM: OnceLock<Client> = OnceLock::new();
    static HOSTED: OnceLock<Client> = OnceLock::new();
    let (roots, cache) = if bundled_origin(url) {
        (TrustRoots::Public, &HOSTED)
    } else {
        (TrustRoots::Operator, &CUSTOM)
    };
    if let Some(client) = cache.get() {
        return Some(client);
    }
    let builder = match roots.http_client_builder() {
        Ok(builder) => builder,
        Err(error) => {
            tracing::debug!(%error, "cloud HTTP TLS policy failed");
            return None;
        }
    };
    let client = match builder.https_only(true).redirect(Policy::none()).build() {
        Ok(client) => client,
        Err(error) => {
            tracing::debug!(%error, "cloud HTTP client build failed");
            return None;
        }
    };
    Some(cache.get_or_init(|| client))
}

extern "C" fn start(id: u64, json: *const c_char) -> *mut c_void {
    if json.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: Swift passes a non-null NUL-terminated JSON string valid for this call.
    let bytes = unsafe { CStr::from_ptr(json) }.to_bytes();
    let request: Result<Request, _> = serde_json::from_slice(bytes);
    let (Ok(request), Ok(runtime)) = (request, mobius_client::shared_runtime()) else {
        return std::ptr::null_mut();
    };
    let task = runtime.spawn(async move {
        let reply = exchange(request).await.unwrap_or_else(|error| Reply {
            status: error as i32,
            retry_after: 0,
            body: Vec::new(),
        });
        // SAFETY: Swift synchronously copies these response bytes before returning.
        unsafe {
            mobius_native_cloud_response(
                id,
                reply.status,
                reply.retry_after,
                reply.body.as_ptr(),
                reply.body.len(),
            );
        }
    });
    Box::into_raw(Box::new(task.abort_handle())).cast()
}

extern "C" fn finish(task: *mut c_void) {
    if task.is_null() {
        return;
    }
    // SAFETY: Swift returns the handle from start exactly once on completion or cancellation.
    let task = unsafe { Box::from_raw(task.cast::<AbortHandle>()) };
    task.abort();
}

pub(super) fn install() {
    // SAFETY: Swift retains two process-lifetime function pointers and calls them with the ABI above.
    unsafe { mobius_native_set_cloud_http(start, finish) }
}

unsafe extern "C" {
    fn mobius_native_set_cloud_http(
        start: extern "C" fn(u64, *const c_char) -> *mut c_void,
        finish: extern "C" fn(*mut c_void),
    );
    fn mobius_native_cloud_response(
        id: u64,
        status: i32,
        retry_after: u32,
        bytes: *const u8,
        length: usize,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nightly_recognizes_only_its_own_hosted_endpoints() {
        for (url, expected) in [
            ("https://mobius-nightly.thinkingsand.dev", true),
            (
                "wss://mobius-0123456789abcdef01234567-gwnightly.thinkingsand.dev",
                true,
            ),
            ("https://mobius.thinkingsand.dev", false),
            (
                "wss://mobius-0123456789abcdef01234567-gwdev.thinkingsand.dev",
                false,
            ),
            ("https://mobius-nightly.thinkingsand.dev.example", false),
        ] {
            assert_eq!(service_origin(&Url::parse(url).unwrap(), true), expected);
        }
    }

    #[test]
    fn selects_public_roots_for_the_bundled_origin() {
        for (url, hosted) in [
            ("https://mobius-prod.thinkingsand.dev/path", true),
            ("https://mobius.thinkingsand.dev/", false),
            ("https://mobius-nightly.thinkingsand.dev/", false),
            (
                "wss://mobius-0123456789abcdef01234567.thinkingsand.dev",
                false,
            ),
            (
                "wss://mobius-0123456789abcdef01234567-gwnightly.thinkingsand.dev",
                false,
            ),
            ("https://MOBIUS-PROD.THINKINGSAND.DEV.:443/", true),
            ("https://mobius-prod.thinkingsand.dev:8443/", false),
            ("https://mobius-prod.thinkingsand.dev.example/", false),
            (
                "https://mobius-prod.thinkingsand.dev@custom.example/",
                false,
            ),
            ("http://mobius-prod.thinkingsand.dev/", false),
            (
                "wss://MOBIUS-0123456789abcdef01234567-GWPROD.THINKINGSAND.DEV.:443",
                true,
            ),
            (
                "wss://mobius-0123456789abcdef01234567-gwprod.thinkingsand.dev:8443",
                false,
            ),
            (
                "wss://mobius-0123456789abcdef01234567-gwprod.thinkingsand.dev.example",
                false,
            ),
        ] {
            assert_eq!(service_origin(&Url::parse(url).unwrap(), false), hosted);
        }
    }

    #[tokio::test]
    async fn carries_retry_after_seconds_to_swift() {
        let throttled = hyper::Response::builder()
            .status(429)
            .header("retry-after", "17")
            .body(reqwest::Body::from("{}"))
            .unwrap();
        let reply = read_response(throttled.into()).await.unwrap();
        assert_eq!((reply.status, reply.retry_after), (429, 17));
    }

    #[tokio::test]
    async fn limits_account_responses_with_and_without_a_declared_length() {
        let chunks: [Result<Vec<u8>, std::io::Error>; 2] = [Ok(vec![0; MAX_RESPONSE]), Ok(vec![1])];
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter(chunks));
        let chunked = hyper::Response::new(body);
        assert_eq!(
            read_response(chunked.into()).await,
            Err(CloudHttpError::Oversized)
        );
        let declared = hyper::Response::new(reqwest::Body::from(vec![0; MAX_RESPONSE + 1]));
        assert_eq!(
            read_response(declared.into()).await,
            Err(CloudHttpError::Oversized)
        );
    }
}
