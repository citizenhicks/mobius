//! Thinking Machines Tinker Serving Chat Completions provider.

use std::sync::LazyLock;

use serde::Serialize;
use serde_json::Value;

use super::REPLAY_REASONING_FIELD;
use super::chat_completions::{Dialect, MessageSource, TextStream, WireContent};
use super::provider::{ModelCatalog, ProviderDefinition, ProviderMetadata};
use crate::Result;

pub(super) static MANIFEST: LazyLock<ProviderMetadata> =
    LazyLock::new(|| crate::config::embedded(include_str!("tinker_provider.toml")));
static CATALOG: LazyLock<ModelCatalog> =
    LazyLock::new(|| ModelCatalog::load("tinker.toml", include_str!("tinker.toml")));

#[derive(Debug)]
struct TinkerDialect;

impl Dialect for TinkerDialect {
    const NAME: &'static str = "Tinker";
    const ID: &'static str = "tinker";
    const STREAM_USAGE: bool = true;
    const TOOL_IMAGES: bool = false;
    type Message<'a> = TinkerMessage<'a>;
    type Stream = TextStream;

    fn supports_image_input(model: &str) -> bool {
        let base = model.split_once(';').map_or(model, |(base, _)| base);
        CATALOG.image_input_models.iter().any(|id| id == base)
    }

    fn message(source: MessageSource<'_>) -> Result<TinkerMessage<'_>> {
        let mut reasoning_content = None;
        let content = match source {
            MessageSource::System(text) => WireContent::Text(text.into()),
            MessageSource::Tool(output) => {
                WireContent::Text(super::chat_completions::tool_text(output)?)
            }
            MessageSource::History { role, item } => {
                if role == "assistant" {
                    reasoning_content = item
                        .get(REPLAY_REASONING_FIELD)
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty());
                }
                WireContent::new(item.get("content"), Self::NAME)?
            }
        };
        Ok(TinkerMessage {
            content: Some(content),
            reasoning_content,
        })
    }
}

#[derive(Default, Serialize)]
struct TinkerMessage<'a> {
    content: Option<WireContent<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
}

pub(super) fn provider() -> ProviderDefinition {
    ProviderDefinition::from_metadata(
        "tinker",
        &MANIFEST,
        MANIFEST.api_key_auth(),
        Some(&CATALOG),
        super::chat_completions::build::<TinkerDialect>,
    )
    .with_credentialless_endpoints()
}

#[cfg(test)]
mod tests;
