//! Declarative, host-pinned Chat Completions providers loaded from `compatible/*_provider.toml`.

use std::sync::{Arc, LazyLock};

use reqwest::Url;

use super::Model;
use super::chat_completions;
use super::provider::{
    BaseUrl, ModelCatalog, ProviderBuildConfig, ProviderCredential, ProviderDefinition,
    ProviderMetadata,
};
use crate::{Error, Result};

struct CompatibleSpec {
    id: &'static str,
    manifest: &'static str,
    catalog: Option<(&'static str, &'static str)>,
}

include!(concat!(env!("OUT_DIR"), "/compatible_providers.rs"));

struct LoadedProvider {
    id: &'static str,
    manifest: ProviderMetadata,
    catalog: Option<ModelCatalog>,
}

static LOADED: LazyLock<Box<[LoadedProvider]>> = LazyLock::new(|| {
    SPECS
        .iter()
        .map(|spec| LoadedProvider {
            id: spec.id,
            manifest: crate::config::embedded(spec.manifest),
            catalog: spec
                .catalog
                .map(|(name, text)| ModelCatalog::load(name, text)),
        })
        .collect()
});

pub(super) fn providers() -> impl Iterator<Item = ProviderDefinition> {
    LOADED.iter().map(|entry| {
        ProviderDefinition::from_compatible(
            entry.id,
            &entry.manifest,
            entry.manifest.api_key_auth(),
            entry.catalog.as_ref(),
            build_provider,
        )
        .with_image_input()
    })
}

/// Builds a compatible provider after checking that its key goes only to its default HTTPS host.
fn build_provider(
    definition: &ProviderDefinition,
    config: ProviderBuildConfig,
    base_url: BaseUrl,
) -> Result<Arc<dyn Model>> {
    if matches!(config.credential, ProviderCredential::ApiKey(_)) {
        let default_url = Url::parse(definition.default_base_url().as_str())
            .map_err(|error| Error::Invalid(format!("invalid default base URL: {error}")))?;
        let host = https_443_host(&default_url).ok_or_else(|| {
            Error::Invalid(format!(
                "provider `{}` default base URL must use https on port 443",
                definition.id()
            ))
        })?;
        let allowed = Url::parse(base_url.as_str())
            .ok()
            .is_some_and(|target| https_443_host(&target) == Some(host));
        if !allowed {
            return Err(Error::Invalid(format!(
                "provider `{}` sends its API key only to https://{host}",
                definition.id()
            )));
        }
    }
    chat_completions::build_compatible(definition, config, base_url)
}

fn https_443_host(url: &Url) -> Option<&str> {
    (url.scheme() == "https" && url.port_or_known_default() == Some(443))
        .then(|| url.host_str())
        .flatten()
}

#[cfg(test)]
mod tests;
