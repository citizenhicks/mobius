//! LiteLLM proxy Chat Completions provider.

use std::sync::{Arc, LazyLock};

use super::Model;
use super::chat_completions;
use super::provider::{BaseUrl, ProviderBuildConfig, ProviderDefinition, ProviderMetadata};
use crate::Result;
use crate::protocol::ToolDiscoveryMode;

static MANIFEST: LazyLock<ProviderMetadata> =
    LazyLock::new(|| crate::config::embedded(include_str!("litellm_provider.toml")));

pub(super) fn provider() -> ProviderDefinition {
    ProviderDefinition::from_metadata(
        "litellm",
        &MANIFEST,
        MANIFEST.api_key_auth(),
        None,
        build_provider,
    )
    .with_error_mapping(classify_error)
    .with_image_input()
}

fn build_provider(
    config: ProviderBuildConfig,
    base_url: BaseUrl,
    _tool_discovery: ToolDiscoveryMode,
) -> Result<Arc<dyn Model>> {
    chat_completions::build_compatible(&provider(), config, base_url)
}

/// The proxy reports its own key, budget and access checks in `error.type`. A spent
/// budget arrives as 400, 422 or 429 depending on the proxy version, so the status
/// alone would read it as a bad request or a retryable rate limit.
fn classify_error(
    error: crate::ProviderError,
    fields: super::transport::ErrorFields<'_>,
) -> crate::ProviderError {
    use crate::FailureClass;
    let class = match fields.kind {
        Some("budget_exceeded") => FailureClass::OutOfCredits,
        Some("token_not_found_in_db" | "expired_key" | "auth_error") => {
            FailureClass::Authentication
        }
        Some(
            "key_model_access_denied"
            | "team_model_access_denied"
            | "user_model_access_denied"
            | "org_model_access_denied"
            | "project_model_access_denied"
            | "agent_model_access_denied",
        ) => FailureClass::Forbidden,
        _ => return super::openai::classify_error(error, fields),
    };
    error.with_class(class)
}

#[cfg(test)]
mod tests;
