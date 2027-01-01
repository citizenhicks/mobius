//! xAI Grok subscription OAuth Responses provider.

use std::sync::{Arc, LazyLock};

use reqwest::Url;

use self::auth::XaiGrokAuth;
use super::browser_auth::{BrowserAuth, is_https_443_host};
use super::provider::{
    BaseUrl, HostedWebSearch, ModelCatalog, ProviderAuth, ProviderBuildConfig, ProviderDefinition,
    ProviderMetadata,
};
use super::responses::OpenAi;
use crate::protocol::ToolDiscoveryMode;
use crate::{Error, Result};

pub(super) mod auth;

pub(super) static MANIFEST: LazyLock<ProviderMetadata> =
    LazyLock::new(|| crate::config::embedded(include_str!("xai_grok_provider.toml")));

pub(super) static CATALOG: LazyLock<ModelCatalog> =
    LazyLock::new(|| ModelCatalog::load("xai_grok.toml", include_str!("xai_grok.toml")));

const PROVIDER_ID: &str = "xai_grok";

pub(super) fn provider() -> ProviderDefinition {
    ProviderDefinition::from_metadata(
        PROVIDER_ID,
        &MANIFEST,
        ProviderAuth::Browser(&BrowserAuth::XAI_GROK),
        Some(&CATALOG),
        build_provider,
    )
    .with_image_input()
}

fn build_provider(
    config: ProviderBuildConfig,
    base_url: BaseUrl,
    tool_discovery: ToolDiscoveryMode,
) -> Result<Arc<dyn super::Model>> {
    validate_endpoint(&base_url)?;
    let auth = config.credential.into_browser::<XaiGrokAuth>(PROVIDER_ID)?;
    if let Some(effort) = config.reasoning_effort.as_deref() {
        let supported = CATALOG
            .models
            .iter()
            .find(|model| model.id == config.model)
            .is_some_and(|model| model.reasoning.iter().any(|preset| preset.id == effort));
        if !supported {
            return Err(Error::Invalid(format!(
                "model `{}` does not support reasoning effort `{effort}`",
                config.model
            )));
        }
    }
    let provider = OpenAi::from_authorization(
        Some(auth),
        base_url,
        config.model,
        config.http,
        config.transport,
    )?
    .with_tool_discovery(tool_discovery)
    .with_image_api(None)
    .with_image_input(true)
    .with_selected_effort(config.reasoning_effort)?;
    let provider = match config.web_search {
        HostedWebSearch::Off => provider,
        HostedWebSearch::Live => provider.with_web_search(),
        HostedWebSearch::Cached => {
            return Err(Error::Invalid(
                "provider `xai_grok` does not support cached web search".into(),
            ));
        }
    };
    Ok(Arc::new(provider))
}

fn validate_endpoint(base_url: &BaseUrl) -> Result<()> {
    let parsed = Url::parse(base_url.as_str())
        .map_err(|error| Error::Invalid(format!("invalid Grok base URL: {error}")))?;
    if !is_https_443_host(&parsed, auth::is_allowed_inference_host) {
        return Err(Error::Invalid(
            "provider `xai_grok` sends its OAuth token only to https://cli-chat-proxy.grok.com or https://*.x.ai"
                .into(),
        ));
    }
    Ok(())
}
