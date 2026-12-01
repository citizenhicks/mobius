//! OpenRouter Responses provider.

use std::sync::Arc;

use super::Model;
use super::provider::BaseUrl;
use super::provider::HostedWebSearch;
use super::provider::ProviderBuildConfig;
use super::provider::ProviderDefinition;
use super::responses::OpenAi;
use crate::Error;
use crate::Result;
use crate::protocol::ToolDiscoveryMode;

pub(super) static MANIFEST: std::sync::LazyLock<super::provider::ProviderMetadata> =
    std::sync::LazyLock::new(|| crate::config::embedded(include_str!("openrouter_provider.toml")));

pub(super) fn provider() -> ProviderDefinition {
    ProviderDefinition::from_metadata(
        "openrouter",
        &MANIFEST,
        MANIFEST.api_key_auth(),
        None,
        build_provider,
    )
    .with_error_mapping(classify_error)
    .with_image_input()
    .with_image_generation()
    .with_credentialless_endpoints()
}

fn build_provider(
    config: ProviderBuildConfig,
    base_url: BaseUrl,
    tool_discovery: ToolDiscoveryMode,
) -> Result<Arc<dyn Model>> {
    let api_key = config.credential.into_optional_api_key("openrouter")?;
    let provider = OpenAi::from_api_key(
        api_key,
        base_url,
        config.model,
        config.http,
        config.transport,
    )?
    .with_error_mapping(classify_error)
    .with_web_search_event_type(
        MANIFEST
            .web_search_type
            .as_deref()
            .ok_or_else(|| Error::Internal("OpenRouter web search wire type is required".into()))?,
    )
    .with_service_tier(config.service_tier)
    .with_max_output_tokens(MANIFEST.max_output_tokens)
    .with_headers(&MANIFEST.headers)
    .with_image_api(Some(super::image_generation::image_api("openrouter")?))
    .with_decisions(MANIFEST.decisions_path.as_deref());
    let provider = match tool_discovery {
        ToolDiscoveryMode::Native => {
            provider.with_inline_tool_search(MANIFEST.tool_search_type.as_deref().ok_or_else(
                || Error::Internal("OpenRouter tool search wire type is required".into()),
            )?)
        }
        ToolDiscoveryMode::Rebuild => provider.with_tool_discovery(ToolDiscoveryMode::Rebuild),
    };
    let provider = provider.with_selected_effort(config.reasoning_effort)?;
    let provider = match config.web_search {
        HostedWebSearch::Off => provider,
        HostedWebSearch::Cached => {
            return Err(Error::Invalid(
                "OpenRouter does not support cached web search".into(),
            ));
        }
        HostedWebSearch::Live => {
            provider.with_hosted_tool(serde_json::json!({"type": MANIFEST.web_search_type}))
        }
    };
    Ok(Arc::new(provider))
}

/// Router policy rejections use a numeric 403 code and a rule-specific message.
fn classify_error(
    error: crate::ProviderError,
    fields: super::transport::ErrorFields<'_>,
) -> crate::ProviderError {
    use crate::FailureClass;
    // Router guardrails can reject before an upstream model supplies a typed error.
    let forbidden = error.status().map(u64::from).or(fields.numeric_code) == Some(403);
    if forbidden
        && (fields.message.is_some_and(|text| {
            text.starts_with("Request blocked by content filter:")
                || text.starts_with("Request blocked: prompt injection patterns detected")
        }) || fields.metadata.is_some_and(|metadata| {
            metadata
                .get("flagged_input")
                .is_some_and(serde_json::Value::is_string)
                && metadata
                    .get("reasons")
                    .is_some_and(serde_json::Value::is_array)
        }))
    {
        return error.with_class(FailureClass::ContentPolicy);
    }
    let class = match fields.error_type {
        Some("content_policy_violation") => FailureClass::ContentPolicy,
        Some("refusal" | "permission_denied") => FailureClass::Forbidden,
        Some("authentication") => FailureClass::Authentication,
        Some("payment_required") => FailureClass::OutOfCredits,
        Some("context_length_exceeded") => FailureClass::ContextLengthExceeded,
        Some("rate_limit_exceeded") => FailureClass::RateLimited,
        Some("provider_overloaded" | "provider_unavailable" | "server" | "timeout") => {
            FailureClass::Transient
        }
        Some("invalid_request" | "invalid_prompt") => FailureClass::InvalidRequest,
        _ => return super::openai::classify_error(error, fields),
    };
    error.with_class(class)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FailureClass;
    use crate::backend::model::transport::http_provider_error;

    #[tokio::test]
    async fn selecting_chat_completions_preserves_the_router_policy() {
        use super::super::endpoints::ProviderModelKind;
        use super::super::provider::ProviderCredential;
        use super::super::test_support::{
            loopback_listener, model_request, read_http_request, record_events,
        };
        use tokio::io::AsyncWriteExt as _;

        let (listener, address) = loopback_listener().await;
        let router = provider();
        let base = BaseUrl::new(format!("http://{address}/v1")).unwrap();
        let endpoint = router
            .with_group_endpoint(
                ProviderModelKind::Language,
                &base,
                "chat_completions",
                "chat/completions",
            )
            .unwrap();
        let transport = super::super::ModelTransportSettings::default();
        let model = router
            .build(ProviderBuildConfig {
                capability: None,
                tool_discovery: None,
                credential: ProviderCredential::ApiKey("fixture".into()),
                model: "fixture-model".into(),
                base_url: Some(endpoint),
                reasoning_effort: None,
                service_tier: None,
                web_search: HostedWebSearch::Off,
                http: transport.streaming_client().unwrap(),
                transport,
            })
            .unwrap();
        let peer = tokio::spawn(async move {
            for (line, mime, body) in [
                (
                    "403 Forbidden",
                    "application/json",
                    r#"{"error":{"code":403,"message":"Request blocked by content filter: tool arguments"}}"#,
                ),
                (
                    "200 OK",
                    "text/event-stream",
                    "data: {\"id\":\"gen-fixture\",\"error\":{\"code\":403,\"metadata\":{\"error_type\":\"content_policy_violation\"}}}\n\n",
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(
                    read_http_request(&mut socket)
                        .await
                        .starts_with("POST /v1/chat/completions ")
                );
                socket.write_all(format!("HTTP/1.1 {line}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let input = [serde_json::json!({"role":"user","content":"hello"})];
        let request = super::super::ModelRequest {
            input: (&input).into(),
            ..model_request()
        };
        for request_id in [None, Some("gen-fixture")] {
            let Err(Error::Provider(error)) = model.respond(request, record_events().0).await
            else {
                panic!("expected provider rejection")
            };
            assert_eq!(
                error.class(),
                FailureClass::ContentPolicy,
                "{request_id:?}: {error}"
            );
            assert_eq!(error.request_id(), request_id);
        }
        peer.await.unwrap();
    }

    #[test]
    fn moderation_is_scoped_to_the_router_that_issued_the_rejection() {
        let body = br#"{"error":{"code":403,"message":"Request blocked by content filter: Content filter redaction would produce invalid tool call arguments"}}"#;
        let status = reqwest::StatusCode::FORBIDDEN;
        let nested = serde_json::json!({"response": {"error": {"code": 403, "message": "Request blocked by content filter: a rule matched"}}});
        let stream =
            super::super::responses::mapped_response_error(&nested, None, provider().error_mapping);
        assert_eq!(stream.class(), FailureClass::ContentPolicy);
        assert!(!stream.is_retryable());
        for event in [
            serde_json::json!({"response":{"error_type":"content_policy_violation","error":{"code":"server_error"}}}),
            serde_json::json!({"error":{"code":403,"metadata":{"error_type":"content_policy_violation"}}}),
        ] {
            let failure = super::super::responses::mapped_response_error(
                &event,
                None,
                provider().error_mapping,
            );
            assert_eq!(failure.class(), FailureClass::ContentPolicy);
            assert!(!failure.is_retryable());
        }
        assert_eq!(
            http_provider_error("Responses", status, body, None, provider().error_mapping).class(),
            FailureClass::ContentPolicy
        );
        assert_eq!(
            http_provider_error(
                "Responses",
                status,
                body,
                None,
                super::super::openai::generic_provider().error_mapping
            )
            .class(),
            FailureClass::Forbidden
        );
        assert_eq!(
            http_provider_error(
                "Responses",
                status,
                br#"{"error":{"code":403,"message":"Account denied"}}"#,
                None,
                classify_error
            )
            .class(),
            FailureClass::Forbidden
        );
    }
}
