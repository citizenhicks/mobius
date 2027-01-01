use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::StatusCode;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::super::super::browser_auth::{
    BrowserAuth, Rfc8628Credential, Rfc8628DeviceLogin, rfc8628_refresh_failure, write_entry,
};
use super::super::validate_endpoint;
use super::*;
use crate::backend::model::provider::BaseUrl;

#[test]
fn refresh_failures_classify_invalid_grant_without_leaking_bodies() {
    let expired = rfc8628_refresh_failure(
        "Grok",
        StatusCode::BAD_REQUEST,
        br#"{"error":"invalid_grant","error_description":"sensitive-token-detail"}"#,
    );
    assert!(matches!(
        expired,
        Error::Auth(message) if message == "Grok session expired; sign in again"
    ));

    let server = rfc8628_refresh_failure(
        "Grok",
        StatusCode::BAD_GATEWAY,
        br#"{"error":"invalid_grant"}"#,
    );
    assert!(matches!(
        server,
        Error::Auth(message) if message == "Grok token refresh failed with HTTP 502 Bad Gateway"
    ));
}

#[test]
fn endpoint_pinning_restricts_bearer_to_xai_and_grok_proxy() {
    for valid in [
        "https://cli-chat-proxy.grok.com/v1",
        "https://api.x.ai/v1",
        "https://x.ai/v1",
    ] {
        validate_endpoint(&BaseUrl::new(valid).expect("base url")).expect("allowed endpoint");
    }
    for invalid in [
        "http://127.0.0.1/v1",
        "https://cli-chat-proxy.grok.com:8443/v1",
        "https://evil.example/v1",
        "https://grok.com/v1",
        "https://x.ai.evil.example/v1",
    ] {
        assert!(
            validate_endpoint(&BaseUrl::new(invalid).expect("base url")).is_err(),
            "endpoint should be rejected: {invalid}"
        );
    }
}

#[tokio::test]
async fn grok_requests_carry_pinned_cli_headers_and_session_identity() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("auth.json");
    write_entry(
        &path,
        PROVIDER_ID,
        Rfc8628Credential {
            access: "grok-access-token".into(),
            refresh: "grok-refresh-token".into(),
            expires: u64::MAX,
        },
    )
    .expect("save credential")
    .1
    .expect("durable credential");

    let auth = XaiGrokAuth::load_with_transport(path, ModelTransportSettings::default())
        .expect("load auth");

    let http = auth
        .authorize_http(true, Some("session-grok"))
        .await
        .expect("HTTP authorization");
    assert_eq!(http.token.as_ref(), "grok-access-token");
    assert_eq!(header(&http, "x-xai-token-auth"), Some("xai-grok-cli"));
    assert_eq!(
        header(&http, "x-authenticateresponse"),
        Some("authenticate-response")
    );
    assert_eq!(header(&http, "x-grok-client-mode"), Some("headless"));
    assert_eq!(
        header(&http, "x-grok-client-identifier"),
        Some("grok-shell")
    );
    assert_eq!(header(&http, "x-grok-client-version"), Some("2.0.31"));
    assert!(
        header(&http, "user-agent").is_some_and(|ua| ua.contains("grok-shell/2.0.31")),
        "user-agent carries pinned grok-shell version"
    );
    assert!(
        http.headers
            .iter()
            .all(|(_, value)| matches!(value, Cow::Borrowed(_))),
        "all Grok headers stay borrowed"
    );
    assert_eq!(header(&http, "x-grok-conv-id"), Some("session-grok"));
    assert_eq!(header(&http, "x-grok-session-id"), Some("session-grok"));
    assert!(auth.authorize_websocket("session-grok").await.is_err());
}

#[test]
fn codex_and_grok_credentials_coexist_in_shared_auth_file() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("auth.json");

    let codex_payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": "account-123"}
        }))
        .expect("jwt payload"),
    );
    write_entry(
        &path,
        "openai_codex",
        serde_json::json!({
            "access": format!("e30.{codex_payload}.sig"),
            "refresh": "codex-refresh",
            "expires": u64::MAX,
            "account_id": "account-123",
        }),
    )
    .expect("save codex")
    .1
    .expect("durable codex");

    assert!(BrowserAuth::CODEX.configured(&path).expect("codex check"));
    assert!(
        !BrowserAuth::XAI_GROK
            .configured(&path)
            .expect("grok absent")
    );

    write_entry(
        &path,
        PROVIDER_ID,
        Rfc8628Credential {
            access: "grok-access".into(),
            refresh: "grok-refresh".into(),
            expires: u64::MAX,
        },
    )
    .expect("save grok")
    .1
    .expect("durable grok");

    assert!(
        BrowserAuth::CODEX
            .configured(&path)
            .expect("codex still present")
    );
    assert!(
        BrowserAuth::XAI_GROK
            .configured(&path)
            .expect("grok present")
    );
}

#[tokio::test]
async fn rfc8628_device_flow_polls_pending_and_rotates_refresh_tokens() {
    let responses: Arc<[(u16, String)]> = Arc::from([
        (
            200,
            serde_json::json!({
                "device_code": "dev-123",
                "user_code": "ABCD-EFGH",
                "verification_uri": "https://accounts.x.ai/oauth2/device",
                "verification_uri_complete": "https://accounts.x.ai/oauth2/device?user_code=ABCD-EFGH",
                "expires_in": 600,
                "interval": 1,
            })
            .to_string(),
        ),
        (400, r#"{"error":"authorization_pending"}"#.into()),
        (
            200,
            serde_json::json!({
                "access_token": "tok-initial",
                "refresh_token": "ref-initial",
                "expires_in": 1,
            })
            .to_string(),
        ),
        (
            200,
            serde_json::json!({
                "access_token": "tok-rotated",
                "refresh_token": "ref-rotated",
                "expires_in": 3600,
            })
            .to_string(),
        ),
    ]);
    let index = Arc::new(AtomicUsize::new(0));
    let base_url = spawn_sequence_server(Arc::clone(&responses), Arc::clone(&index)).await;

    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("auth.json");
    let settings = ModelTransportSettings::default();

    let login = Rfc8628DeviceLogin::start_at(
        XaiGrokAuth::spec(),
        settings,
        &format!("{base_url}/device/code"),
    )
    .await
    .expect("start device login")
    .with_poll_interval(Duration::from_millis(5));
    assert_eq!(login.user_code(), "ABCD-EFGH");
    assert_eq!(
        login.verification_url(),
        "https://accounts.x.ai/oauth2/device?user_code=ABCD-EFGH"
    );

    login
        .complete_at(path.clone(), &format!("{base_url}/token"))
        .await
        .expect("complete device login");

    let auth = Rfc8628Auth::load_with_transport(XaiGrokAuth::spec(), &path, settings)
        .expect("load saved token");
    let refreshed = auth
        .resolve_token_at(Some("tok-initial"), &format!("{base_url}/token"))
        .await
        .expect("rotate refresh token");
    assert_eq!(refreshed, "tok-rotated");
    assert_eq!(index.load(Ordering::SeqCst), 4);
}

fn header<'a>(authorization: &'a ResolvedAuthorization<'_>, name: &str) -> Option<&'a str> {
    authorization
        .headers
        .iter()
        .find_map(|(header, value)| header.eq_ignore_ascii_case(name).then_some(value.as_ref()))
}

async fn spawn_sequence_server(responses: Arc<[(u16, String)]>, index: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buffer = [0u8; 4096];
            drop(stream.read(&mut buffer).await);
            let step = index.fetch_add(1, Ordering::SeqCst);
            let (status, body) = responses
                .get(step)
                .map_or((500, String::new()), |(s, b)| (*s, b.clone()));
            let reply = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(stream.write_all(reply.as_bytes()).await);
        }
    });
    format!("http://{addr}")
}
