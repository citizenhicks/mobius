use tokio::io::AsyncWriteExt as _;

use super::*;
use crate::backend::model::ModelTransportSettings;
use crate::backend::model::provider::{HostedWebSearch, ProviderCredential};
use crate::backend::model::test_support::{
    loopback_listener, model_request, read_http_request, record_events,
};
use crate::backend::model::transport::http_provider_error;
use crate::{Error, FailureClass};

/// The body a LiteLLM proxy returns when the key's budget is spent.
const BUDGET_EXCEEDED: &[u8] = br#"{"error":{"message":"Budget has been exceeded! Key=reader Current cost: 0.0, Max budget: 0.0","type":"budget_exceeded","param":null,"code":"422"}}"#;

fn build(base_url: BaseUrl, credential: ProviderCredential) -> Result<Arc<dyn Model>> {
    let transport = ModelTransportSettings::default();
    provider().build(ProviderBuildConfig {
        capability: None,
        tool_discovery: None,
        credential,
        model: "proxy-model".into(),
        base_url: Some(base_url),
        reasoning_effort: None,
        service_tier: None,
        web_search: HostedWebSearch::Off,
        http: transport.streaming_client()?,
        transport,
    })
}

fn class(status: u16, body: &[u8], mapping: super::super::transport::ErrorMapping) -> FailureClass {
    http_provider_error(
        "Chat Completions",
        reqwest::StatusCode::from_u16(status).unwrap(),
        body,
        None,
        mapping,
    )
    .class()
}

#[test]
fn defaults_to_a_local_proxy_and_accepts_the_operators_endpoint() {
    let definition = provider();
    assert_eq!(
        definition.default_base_url().as_str(),
        "http://localhost:4000/v1"
    );
    for base in [
        "http://localhost:4000/v1",
        "http://127.0.0.1:4000",
        "https://litellm.example.com/v1",
    ] {
        assert!(
            build(
                BaseUrl::new(base).unwrap(),
                ProviderCredential::ApiKey("sk-proxy".into())
            )
            .is_ok(),
            "{base}"
        );
    }
    assert!(BaseUrl::new("http://litellm.example.com/v1").is_err());
    assert!(!definition.supports_credentialless_endpoints());
}

#[test]
fn proxy_budget_key_and_access_errors_keep_their_meaning() {
    for status in [400, 422, 429] {
        let failure = http_provider_error(
            "Chat Completions",
            reqwest::StatusCode::from_u16(status).unwrap(),
            BUDGET_EXCEEDED,
            None,
            classify_error,
        );
        assert_eq!(failure.class(), FailureClass::OutOfCredits, "{status}");
        assert!(!failure.is_retryable(), "{status}");
    }
    for kind in ["token_not_found_in_db", "expired_key", "auth_error"] {
        let body = format!(
            r#"{{"error":{{"message":"Authentication Error","type":"{kind}","param":"key","code":"401"}}}}"#
        );
        assert_eq!(
            class(401, body.as_bytes(), classify_error),
            FailureClass::Authentication,
            "{kind}"
        );
    }
    for kind in ["key_model_access_denied", "team_model_access_denied"] {
        let body = format!(
            r#"{{"error":{{"message":"key not allowed to access model","type":"{kind}","param":"model","code":"401"}}}}"#
        );
        assert_eq!(
            class(401, body.as_bytes(), classify_error),
            FailureClass::Forbidden,
            "{kind}"
        );
    }
    // Upstream errors the proxy passes through keep the shared classification.
    let rate_limited = br#"{"error":{"message":"rate limited","type":"rate_limit_error","param":null,"code":"429"}}"#;
    assert_eq!(
        class(429, rate_limited, classify_error),
        class(
            429,
            rate_limited,
            crate::backend::model::openai::classify_error
        )
    );
    // Without this mapping a spent budget reads as something else.
    assert_ne!(
        class(
            422,
            BUDGET_EXCEEDED,
            crate::backend::model::openai::classify_error
        ),
        FailureClass::OutOfCredits
    );
}

#[tokio::test]
async fn sends_the_key_to_the_proxy_and_reports_a_spent_budget() {
    let (listener, address) = loopback_listener().await;
    let model = build(
        BaseUrl::new(format!("http://{address}/v1")).unwrap(),
        ProviderCredential::ApiKey("sk-proxy".into()),
    )
    .unwrap();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut socket).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    BUDGET_EXCEEDED.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.write_all(BUDGET_EXCEEDED).await.unwrap();
        request
    });
    let input = [serde_json::json!({"role": "user", "content": "hello"})];
    let request = crate::backend::model::ModelRequest {
        input: (&input).into(),
        ..model_request()
    };
    let Err(Error::Provider(error)) = model.respond(request, record_events().0).await else {
        panic!("expected the proxy's budget rejection")
    };
    assert_eq!(error.class(), FailureClass::OutOfCredits);
    let request = peer.await.unwrap();
    assert!(
        request.starts_with("POST /v1/chat/completions "),
        "{request}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-proxy"),
        "{request}"
    );
}
