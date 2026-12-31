use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde_json::json;
use tokio::io::AsyncWriteExt as _;

use super::{SPECS, https_443_host, providers};
use crate::backend::model::chat_completions::{ChatStream, TextStream};
use crate::backend::model::endpoints::ProviderModelKind;
use crate::backend::model::provider::{
    BaseUrl, HostedWebSearch, ProviderBuildConfig, ProviderCredential, ProviderDefinition,
    provider as definition_by_id,
};
use crate::backend::model::test_support::{
    loopback_listener, model_request, read_http_request, record_events,
};
use crate::backend::model::transport::SseHandler;
use crate::backend::model::{Model, ModelTransportSettings, chat_completions};
use crate::protocol::ModelEvent;
use crate::{Error, FailureClass, Result};

fn build(
    definition: &ProviderDefinition,
    base_url: BaseUrl,
    credential: ProviderCredential,
) -> Result<Arc<dyn Model>> {
    let http = ModelTransportSettings::default().streaming_client()?;
    definition.build(ProviderBuildConfig {
        capability: None,
        tool_discovery: None,
        credential,
        model: definition
            .default_model()
            .unwrap_or("test-model")
            .to_owned(),
        base_url: Some(base_url),
        reasoning_effort: None,
        service_tier: None,
        web_search: HostedWebSearch::Off,
        http,
        transport: ModelTransportSettings::default(),
    })
}

#[test]
fn api_key_is_sent_only_to_each_compatible_providers_exact_host() {
    assert!(!SPECS.is_empty());
    for definition in providers() {
        let id = definition.id();
        let default_url =
            Url::parse(definition.default_base_url().as_str()).expect("valid default URL");
        let host = https_443_host(&default_url)
            .unwrap_or_else(|| panic!("{id} default base_url must use https on port 443"));
        for allowed in [
            format!("https://{host}/v1"),
            format!("https://{host}:443/v1/"),
        ] {
            assert!(
                build(
                    &definition,
                    BaseUrl::new(allowed.as_str()).unwrap(),
                    ProviderCredential::ApiKey("test-key".into()),
                )
                .is_ok(),
                "{id}: {allowed}"
            );
        }
        let apex = host.strip_prefix("api.").unwrap_or(host);
        let mut foreign = vec![
            format!("https://{host}.example.net/v1"),
            format!("https://evil.example/{host}/v1"),
            format!("https://{host}:8443/v1"),
            format!("https://tools.{apex}/v1"),
            "http://localhost/v1".to_owned(),
        ];
        if apex != host {
            foreign.push(format!("https://{apex}/v1"));
        }
        for url in foreign {
            let error = build(
                &definition,
                BaseUrl::new(url.as_str()).unwrap(),
                ProviderCredential::ApiKey("test-key".into()),
            )
            .err()
            .unwrap_or_else(|| panic!("{id}: {url} must not receive the key"));
            assert!(
                error
                    .to_string()
                    .contains(&format!("only to https://{host}")),
                "{id}: unexpected error {error}"
            );
        }
        assert!(!definition.supports_credentialless_endpoints(), "{id}");
        assert!(
            build(
                &definition,
                BaseUrl::new("https://proxy.example/v1").unwrap(),
                ProviderCredential::Credentialless,
            )
            .is_err(),
            "{id}: no keyless custom endpoints"
        );
    }
}

#[test]
fn bound_endpoints_belong_to_the_provider_that_created_them() {
    for definition in providers() {
        let base = definition.default_base_url().share();
        for owner in [definition.id(), "responses"] {
            let endpoint = definition_by_id(owner)
                .unwrap()
                .with_group_endpoint(
                    ProviderModelKind::Language,
                    &base,
                    "chat_completions",
                    "chat/completions",
                )
                .unwrap();
            let built = build(
                &definition,
                endpoint,
                ProviderCredential::ApiKey("test-key".into()),
            );
            if owner == definition.id() {
                assert!(built.is_ok(), "{}", definition.id());
            } else {
                assert!(
                    matches!(built, Err(Error::Invalid(message)) if message.contains("different provider")),
                    "{}",
                    definition.id()
                );
            }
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
            .write_all(
                format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/v1/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("redirect response");
        request
    });
    let client = ModelTransportSettings::default()
        .streaming_client()
        .unwrap();
    let base = BaseUrl::new(format!("http://{address}/v1")).unwrap();
    let definition = providers()
        .next()
        .expect("at least one compatible provider");
    chat_completions::post(
        &client,
        &base,
        Some("test-key"),
        b"{}".to_vec(),
        definition.label(),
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
async fn manifest_headers_are_sent_on_compatible_requests() {
    let mut checked = 0usize;
    for definition in providers().filter(|definition| !definition.headers.is_empty()) {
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
            definition.label(),
            Some(definition.headers),
            super::super::openai::classify_error,
        )
        .await
        .expect("response");

        let request = server.await.expect("server").to_ascii_lowercase();
        assert!(request.starts_with("post /v1/chat/completions http/1.1\r\n"));
        assert!(request.contains("authorization: bearer test-key\r\n"));
        for (name, value) in definition.headers {
            let expected = format!(
                "{}: {}\r\n",
                name.to_ascii_lowercase(),
                value.to_ascii_lowercase()
            );
            assert!(
                request.contains(&expected),
                "{}: missing header {name}: {value}",
                definition.id()
            );
        }
        checked += 1;
    }
    assert!(
        checked > 0,
        "expected at least one compatible provider with headers"
    );
}

#[tokio::test]
async fn output_cap_and_spent_key_limit_are_enforced() {
    let mut checked = 0usize;
    for definition in providers().filter(|definition| definition.max_output_tokens.is_some()) {
        let max_output = definition.max_output_tokens.expect("max_output_tokens");
        let default_model = definition.default_model().expect("default model");
        let (listener, address) = loopback_listener().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("connection");
            let request = read_http_request(&mut stream).await;
            let body = r#"{"error":{"type":"billing_error","code":"key_limit_reached","message":"This request could cost more than what is left of the monthly limit of this key or its parent key."},"request_id":"req_fixture"}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .expect("response");
            request
        });
        let transport = ModelTransportSettings::default();
        let model = chat_completions::build_compatible(
            &definition,
            ProviderBuildConfig {
                capability: None,
                tool_discovery: None,
                credential: ProviderCredential::ApiKey("test-key".into()),
                model: default_model.to_owned(),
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
        let input = [json!({"role": "user", "content": "hello"})];
        let request = crate::backend::model::ModelRequest {
            input: (&input).into(),
            ..model_request()
        };
        let Err(Error::Provider(error)) = model.respond(request, record_events().0).await else {
            panic!(
                "{}: expected the spent limit to be reported",
                definition.id()
            )
        };
        assert_eq!(error.class(), FailureClass::OutOfCredits);
        assert!(!error.is_retryable());
        assert_eq!(error.request_id(), Some("req_fixture"));

        let request = server.await.expect("server");
        let (_, body) = request.split_once("\r\n\r\n").expect("request body");
        let body: serde_json::Value = serde_json::from_str(body).expect("JSON body");
        assert_eq!(body["max_completion_tokens"], max_output);
        assert_eq!(body["model"], default_model);
        checked += 1;
    }
    assert!(
        checked > 0,
        "expected at least one compatible provider with max_output_tokens"
    );
}

#[tokio::test]
async fn stream_normalizes_text_tools_and_usage() {
    let (events, seen) = record_events();
    let mut stream = TextStream::default();
    for chunk in [
        json!({"choices": [{"delta": {"reasoning_content": "Plan.", "content": "Reading."}}], "usage": null}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "call-1",
            "function": {"name": "read", "arguments": "{\"path\":\"README.md\"}"}
        }]}}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17}}),
    ] {
        stream
            .apply_data(&chunk.to_string(), &events)
            .await
            .expect("chunk");
    }
    stream.apply_data("[DONE]", &events).await.expect("done");

    let output = stream.finish().expect("output");
    assert_eq!(output.tool_calls()[0].arguments["path"], "README.md");
    assert_eq!(output.usage().input_tokens, 12);
    assert_eq!(output.usage().output_tokens, 5);
    assert!(matches!(
        seen.lock().expect("events").as_slice(),
        [ModelEvent::ReasoningDelta(_), ModelEvent::TextDelta(_)]
    ));
}
