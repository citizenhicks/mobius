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
fn api_key_is_sent_only_to_the_exact_trustedrouter_host() {
    for allowed in [
        "https://api.trustedrouter.com/v1",
        "https://api.trustedrouter.com:443/v1/",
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
        "https://api.trustedrouter.com.example.net/v1",
        "https://trustedrouter.com/v1",
        "https://evil.example/api.trustedrouter.com/v1",
        "https://api.trustedrouter.com:8443/v1",
        "https://tools.trustedrouter.com/v1",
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
                .contains("only to https://api.trustedrouter.com")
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

#[tokio::test]
async fn requests_carry_the_key_and_app_attribution() {
    let (listener, address) = loopback_listener().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        let request = read_http_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("response");
        request
    });
    let client = ModelTransportSettings::default()
        .streaming_client()
        .unwrap();
    let base = BaseUrl::new(format!("http://{address}/v1")).unwrap();
    chat_completions::post(
        &client,
        &base,
        Some("test-key"),
        b"{}".to_vec(),
        "TrustedRouter",
        Some(provider().headers),
        super::super::openai::classify_error,
    )
    .await
    .expect("response");

    let request = server.await.expect("server").to_ascii_lowercase();
    assert!(request.starts_with("post /v1/chat/completions http/1.1\r\n"));
    assert!(request.contains("authorization: bearer test-key\r\n"));
    assert!(request.contains("x-title: mobius\r\n"));
    assert!(request.contains("http-referer: https://mobius.thinkingsand.dev\r\n"));
}
