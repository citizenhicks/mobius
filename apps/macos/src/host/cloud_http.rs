//! Account HTTP runs on the shared Tokio runtime with the external TLS policy.
use reqwest::{Client, Method, redirect::Policy};
use serde::Deserialize;
use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::task::AbortHandle;

#[derive(Deserialize)]
struct Request {
    url: String,
    platform: bool,
    method: String,
    authorization: Option<String>,
    body: Option<String>,
    timeout: u64,
}

const MAX_RESPONSE: usize = 64 * 1024;
const OVERSIZED: i32 = -2;

async fn exchange(client: &Client, request: Request) -> Result<(i32, Vec<u8>), i32> {
    let method = Method::from_bytes(request.method.as_bytes()).map_err(|_invalid_method| -1)?;
    let mut http = client
        .request(method, request.url)
        .timeout(Duration::from_secs(request.timeout))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(authorization) = request.authorization {
        let mut value = reqwest::header::HeaderValue::try_from(authorization)
            .map_err(|_invalid_authorization| -1)?;
        value.set_sensitive(true);
        http = http.header(reqwest::header::AUTHORIZATION, value);
    }
    if let Some(body) = request.body {
        http = http
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    let response = http.send().await.map_err(|_transport| -1)?;
    read_response(response).await
}

async fn read_response(mut response: reqwest::Response) -> Result<(i32, Vec<u8>), i32> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return Err(OVERSIZED);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_read| -1)? {
        if chunk.len() > MAX_RESPONSE - data.len() {
            return Err(OVERSIZED);
        }
        data.extend_from_slice(&chunk);
    }
    Ok((i32::from(response.status().as_u16()), data))
}

fn client(platform: bool) -> Option<&'static Client> {
    use mobius::protocol::tls::external;
    static CUSTOM: OnceLock<Client> = OnceLock::new();
    static PLATFORM: OnceLock<Client> = OnceLock::new();
    let cache = if platform { &PLATFORM } else { &CUSTOM };
    if let Some(client) = cache.get() {
        return Some(client);
    }
    // Swift matches the final request URL against the bundled Cloudflare origin.
    let builder = if platform {
        external::platform_http_client_builder().ok()?
    } else {
        external::http_client_builder(None)
            .ok()?
            .https_only(true)
            .redirect(Policy::none())
    };
    let client = builder.build().ok()?;
    Some(cache.get_or_init(|| client))
}

extern "C" fn start(id: u64, json: *const c_char) -> *mut c_void {
    // SAFETY: Swift passes a non-null NUL-terminated JSON string valid for this call.
    let bytes = unsafe { CStr::from_ptr(json) }.to_bytes();
    let (Ok(request), Ok(runtime)) = (
        serde_json::from_slice::<Request>(bytes),
        mobius_client::shared_runtime(),
    ) else {
        return std::ptr::null_mut();
    };
    let task = runtime.spawn(async move {
        let result = match client(request.platform) {
            Some(client) => exchange(client, request).await,
            None => Err(-1),
        };
        let (status, bytes) = result.unwrap_or_else(|error| (error, Vec::new()));
        // SAFETY: Swift synchronously copies these response bytes before returning.
        unsafe { mobius_native_cloud_response(id, status, bytes.as_ptr(), bytes.len()) }
    });
    Box::into_raw(Box::new(task.abort_handle())).cast()
}

extern "C" fn finish(task: *mut c_void) {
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
    fn mobius_native_cloud_response(id: u64, status: i32, bytes: *const u8, length: usize);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limits_account_responses_with_and_without_a_declared_length() {
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(vec![0; MAX_RESPONSE]),
            Ok(vec![1]),
        ]));
        let chunked = hyper::Response::new(body);
        assert_eq!(read_response(chunked.into()).await, Err(OVERSIZED));
        let declared = hyper::Response::new(reqwest::Body::from(vec![0; MAX_RESPONSE + 1]));
        assert_eq!(read_response(declared.into()).await, Err(OVERSIZED));
    }
}
