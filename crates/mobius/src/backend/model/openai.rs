//! Configurable Responses provider registration.

use super::Model;
use super::provider::{BaseUrl, ProviderBuildConfig, ProviderDefinition};
use crate::Result;
use crate::protocol::ToolDiscoveryMode;

pub use super::responses::OpenAi;

pub(super) static MANIFEST: std::sync::LazyLock<super::provider::ProviderMetadata> =
    std::sync::LazyLock::new(|| crate::config::embedded(include_str!("openai_provider.toml")));
pub(super) fn generic_provider() -> ProviderDefinition {
    ProviderDefinition::from_metadata(
        "responses",
        &MANIFEST,
        MANIFEST.api_key_auth(),
        None,
        build_generic,
    )
    .with_image_input()
    .with_image_generation()
    .with_voice_models(
        &super::realtime::OPENAI_MODELS,
        super::realtime::VoiceApi::OpenAi,
    )
    .with_credentialless_endpoints()
}

fn build_generic(
    config: ProviderBuildConfig,
    base_url: BaseUrl,
    tool_discovery: ToolDiscoveryMode,
) -> Result<std::sync::Arc<dyn Model>> {
    let api_key = config.credential.into_optional_api_key("responses")?;
    let native_voice = config.capability == Some(crate::protocol::ModelCapability::RealtimeVoice)
        || generic_provider().supports_at(
            crate::protocol::ModelCapability::RealtimeVoice,
            Some(base_url.as_str()),
        );
    let provider = OpenAi::from_api_key(
        api_key,
        base_url,
        config.model,
        config.http,
        config.transport,
    )?
    .with_tool_discovery(tool_discovery)
    .with_service_tier(config.service_tier);
    let provider = if native_voice {
        provider.with_openai_realtime_voice()?
    } else {
        provider
    };
    Ok(std::sync::Arc::new(
        provider.with_selected_effort(config.reasoning_effort)?,
    ))
}

/// Classifies errors for providers speaking the OpenAI-compatible error dialect.
pub(super) fn classify_error(
    error: crate::ProviderError,
    fields: super::transport::ErrorFields<'_>,
) -> crate::ProviderError {
    use crate::FailureClass;
    let class = error.class();
    let codes = [fields.code, fields.kind];
    if codes.into_iter().flatten().any(is_quota_code) {
        return error.with_class(FailureClass::OutOfCredits);
    }
    for code in codes.into_iter().flatten() {
        let mapped = match code {
            "context_length_exceeded" => FailureClass::ContextLengthExceeded,
            "content_policy_violation" | "content_filter" => FailureClass::ContentPolicy,
            "authentication_error" | "invalid_api_key" | "expired_secret_key" => {
                FailureClass::Authentication
            }
            "permission_error" => FailureClass::Forbidden,
            "rate_limit_error" | "rate_limit_exceeded" => FailureClass::RateLimited,
            "server_error" => FailureClass::Transient,
            "invalid_request_error" if class == FailureClass::Other => FailureClass::InvalidRequest,
            _ => continue,
        };
        return error.with_class(mapped);
    }
    if class == FailureClass::InvalidRequest
        && let Some(message) = fields.message
    {
        let text = message.to_ascii_lowercase();
        if ["prompt is too long", "context length", "context window"]
            .iter()
            .any(|s| text.contains(s))
        {
            return error.with_class(FailureClass::ContextLengthExceeded);
        }
        if ["requires more credits", "insufficient credits"]
            .iter()
            .any(|s| text.contains(s))
        {
            return error.with_class(FailureClass::OutOfCredits);
        }
    }
    error
}

pub(super) fn is_quota_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_quota"
            | "quota_exceeded"
            | "billing_hard_limit_reached"
            | "billing_not_active"
            | "usage_limit_reached"
            | "credit_limit_exceeded"
    )
}
