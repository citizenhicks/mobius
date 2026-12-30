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
fn api_key_is_sent_only_to_the_exact_martllm_host() {
    for allowed in [
        "https://api.martllm.com/v1",
        "https://api.martllm.com:443/v1/",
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
        "https://api.martllm.com.example.net/v1",
        "https://martllm.com/v1",
        "https://evil.example/api.martllm.com/v1",
        "https://api.martllm.com:8443/v1",
        "https://tools.martllm.com/v1",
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
                .contains("only to https://api.martllm.com")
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
    for id in ["martllm", "responses"] {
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
        if id == "martllm" {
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
        "MartLLM",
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
