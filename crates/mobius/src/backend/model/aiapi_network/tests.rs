use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

use super::*;
use crate::backend::model::ModelTransportSettings;
use crate::backend::model::provider::HostedWebSearch;
use crate::backend::model::test_support::{loopback_listener, read_http_request};

fn build(base_url: BaseUrl, credential: ProviderCredential) -> Result<Arc<dyn Model>> {
    let http = ModelTransportSettings::default().streaming_client()?;
    provider().build(ProviderBuildConfig {
        capability: None,
        tool_discovery: None,
        credential,
        model: CATALOG.default_model.clone().expect("default model"),
        base_url: Some(base_url),
        reasoning_effort: None,
        service_tier: None,
        web_search: HostedWebSearch::Off,
        http,
        transport: ModelTransportSettings::default(),
    })
}

#[test]
fn api_key_is_sent_only_to_the_exact_aiapi_network_host() {
    for allowed in [
        "https://api.aiapi.network/v1",
        "https://api.aiapi.network:443/v1/",
    ] {
        assert!(
            build(
                BaseUrl::new(allowed).unwrap(),
                ProviderCredential::ApiKey("test-key".into())
            )
            .is_ok(),
            "{allowed}"
        );
    }
    for foreign in [
        "https://api.aiapi.network.example.net/v1",
        "https://aiapi.network/v1",
        "https://evil.example/api.aiapi.network/v1",
        "https://api.aiapi.network:8443/v1",
        "https://tools.aiapi.network/v1",
        "http://localhost/v1",
    ] {
        let error = build(
            BaseUrl::new(foreign).unwrap(),
            ProviderCredential::ApiKey("test-key".into()),
        )
        .err()
        .unwrap_or_else(|| panic!("{foreign} must not receive the key"));
        assert!(
            error
                .to_string()
                .contains("only to https://api.aiapi.network")
        );
    }
    assert!(!provider().supports_credentialless_endpoints());
    assert!(
        build(
            BaseUrl::new("https://proxy.example/v1").unwrap(),
            ProviderCredential::Credentialless
        )
        .is_err(),
        "no keyless custom endpoints"
    );
}

#[test]
fn bound_endpoints_belong_to_the_provider_that_created_them() {
    use crate::backend::model::endpoints::ProviderModelKind;
    use crate::backend::model::provider::provider as definition;

    let base = provider().default_base_url().share();
    for id in ["aiapi_network", "responses"] {
        let endpoint = definition(id)
            .unwrap()
            .with_group_endpoint(
                ProviderModelKind::Language,
                &base,
                "chat_completions",
                "chat/completions",
            )
            .unwrap();
        let built = build(endpoint, ProviderCredential::ApiKey("test-key".into()));
        if id == "aiapi_network" {
            assert!(built.is_ok());
        } else {
            assert!(
                matches!(built, Err(Error::Invalid(message)) if message.contains("different provider"))
            );
        }
    }
}

#[tokio::test]
async fn api_key_does_not_follow_a_redirect_to_another_host() {
    let (destination, target) = loopback_listener().await;
    let (source, address) = loopback_listener().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = source.accept().await.expect("source connection");
        let request = read_http_request(&mut stream).await;
        stream
            .write_all(format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/v1/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .expect("redirect response");
        request
    });
    let client = ModelTransportSettings::default()
        .streaming_client()
        .unwrap();
    let base = BaseUrl::new(format!("http://{address}/v1")).unwrap();
    super::super::chat_completions::post(
        &client,
        &base,
        Some("test-key"),
        b"{}".to_vec(),
        "AI API (aiapi.network)",
        None,
        super::super::openai::classify_error,
    )
    .await
    .expect_err("a redirect is not followed");

    let request = server.await.expect("server").to_ascii_lowercase();
    assert!(request.starts_with("post /v1/chat/completions http/1.1\r\n"));
    assert!(request.contains("authorization: bearer test-key"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), destination.accept())
            .await
            .is_err(),
        "the redirect target received a connection"
    );
}

#[tokio::test]
async fn requests_cap_output_and_a_spent_key_limit_is_not_retried() {
    use crate::FailureClass;
    use crate::backend::model::test_support::{model_request, record_events};

    let (listener, address) = loopback_listener().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        let request = read_http_request(&mut stream).await;
        let body = r#"{"error":{"type":"billing_error","code":"key_limit_reached","message":"This request could cost more than what is left of the monthly limit of this key or its parent key."},"request_id":"req_fixture"}"#;
        stream
            .write_all(format!("HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
            .await
            .expect("response");
        request
    });
    let transport = ModelTransportSettings::default();
    let model = chat_completions::build_compatible(
        &provider(),
        ProviderBuildConfig {
            capability: None,
            tool_discovery: None,
            credential: ProviderCredential::ApiKey("test-key".into()),
            model: CATALOG.default_model.clone().expect("default model"),
            base_url: None,
            reasoning_effort: None,
            service_tier: None,
            web_search: HostedWebSearch::Off,
            http: transport.streaming_client().unwrap(),
            transport,
        },
        BaseUrl::new(format!("http://{address}/v1")).unwrap(),
    )
    .unwrap();
    let input = [serde_json::json!({"role": "user", "content": "hello"})];
    let request = crate::backend::model::ModelRequest {
        input: (&input).into(),
        ..model_request()
    };
    let Err(Error::Provider(error)) = model.respond(request, record_events().0).await else {
        panic!("expected the spent limit to be reported")
    };
    assert_eq!(error.class(), FailureClass::OutOfCredits);
    assert!(!error.is_retryable());
    assert_eq!(error.request_id(), Some("req_fixture"));

    let request = server.await.expect("server");
    let (_, body) = request.split_once("\r\n\r\n").expect("request body");
    let body: serde_json::Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(body["max_completion_tokens"], 32_000);
    assert_eq!(body["model"], "deepseek-v4.1-flash");
}
