//! Validated gateway configuration and owner-only persistence.

pub(crate) mod auto_routing;
mod runtime;
mod store;
mod validation;
mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::harness::mobius::DEFAULT_MAX_MODEL_STEPS;
use crate::harness::mobius::provider_catalog;
use mobius::backend::model::provider::{
    BaseUrl, ModelPreset, ProviderAuth, ProviderDefinition, default_provider, provider,
};
use mobius::contract::STORAGE;
use mobius::protocol::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) use crate::wire::ConfiguredModel;
#[cfg(test)]
use crate::wire::RoutineInteractionPolicy;
use crate::wire::{
    AgentComposition, DailyUsage, DictationTarget, ProviderConfig, ProviderEndpointAuth,
    ProviderTint, VersionedAgentConfig, WorkspaceInfo,
};
use crate::{Error, Result};

pub use self::runtime::RuntimeConfig;
pub use self::store::{
    ConfigStore, CredentialStore, ResolvedCredential, load_secret_file, state_dir, unix_day,
};
pub(crate) use self::store::{UsageStore, validate_credential};
pub use self::validation::validate_agent_composition;
use self::validation::{
    invalid_cloudflare_hostname, validate_agent_composition_with_ceilings,
    validate_cloudflare_token, validate_configured_provider,
    validate_configured_provider_selection, validate_custom_model_route_count,
};
pub(crate) use self::validation::{validate_bot_compatibility, validate_mobius_settings};
pub(crate) use self::workspace::{
    CanonicalWorkspace, create_workspace_directory, local_user_name, validate_chat_workspace,
    workspace_id,
};
pub use crate::server::ConnectionPolicy;

pub(crate) const MAX_CAPACITY: usize = 4_096;

pub(crate) fn bounded<T>(name: &str, value: T, range: std::ops::RangeInclusive<T>) -> Result<()>
where
    T: Copy + PartialOrd + std::fmt::Display,
{
    if !range.contains(&value) {
        return Err(Error::Invalid(format!(
            "{name} must be between {} and {}",
            range.start(),
            range.end()
        )));
    }
    Ok(())
}
pub(crate) const CHAT_SPEC_METADATA_KEY: &str = "mobius_gateway.chat";
const CONFIG_FILE: &str = "gateway.toml";
const CLOUDFLARE_TOKEN_FILE: &str = "cloudflare-token";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_CREDENTIAL_STATE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_SYSTEM_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 byte length accepted for a provider credential.
pub const MAX_PROVIDER_API_KEY_BYTES: usize = 16 * 1024;
const MAX_PROVIDER_CATALOG_ENTRIES: usize = 64;
const MAX_PROVIDER_CATALOG_ENTRY_BYTES: usize = 1024;
const MAX_PROVIDER_CATALOG_BYTES: usize = 16 * 1024;
const MAX_CUSTOM_MODEL_ROUTES: usize = 64;
/// Maximum UTF-8 byte length accepted for a Cloudflare tunnel token.
pub const MAX_CLOUDFLARE_TOKEN_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 byte length accepted for a provider label.
pub const MAX_PROVIDER_LABEL_BYTES: usize = 128;
/// Maximum byte length accepted for a named Cloudflare tunnel hostname.
pub const MAX_HOSTNAME_BYTES: usize = 253;
const MAX_WORKSPACE_DIRECTORY_NAME_BYTES: usize = 255;
const MAX_ATTACHED_FOLDERS: usize = 8;
const SECONDS_PER_DAY: u64 = 86_400;
const USAGE_HISTORY_DAYS: u64 = 52 * 7;

/// Default loopback listener used by a local gateway.
pub const DEFAULT_LISTEN: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8741);

/// Default system prompt installed by `mobius-gateway init`.
pub const DEFAULT_SYSTEM_PROMPT: &str = include_str!("config/default_prompt.md");

/// Context window used for custom models without an advertised preset.
pub const DEFAULT_CONTEXT_WINDOW: i64 = 272_000;

/// Certificate paths required by a TLS listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// The certificate.
    pub certificate: PathBuf,
    /// The private key.
    pub private_key: PathBuf,
    /// Optional RSA/ECDSA identity for HTTPS webhook senders that use hybrid key exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookTlsIdentity>,
}

/// Certificate chain and matching key dedicated to HTTP webhook ingress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookTlsIdentity {
    /// PEM leaf, intermediates and root CA for the HTTPS service hostname.
    pub certificate: PathBuf,
    /// PEM private key for the HTTPS leaf.
    pub private_key: PathBuf,
}

/// Cloudflare Tunnel exposure selected for this gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum CloudflareConfig {
    /// Account-free tunnel with an address assigned at process startup.
    Quick,
    /// User-owned tunnel with a stable published hostname.
    Named {
        /// The published tunnel hostname.
        hostname: String,
    },
}

/// Durable machine-wide settings and defaults for one gateway process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    storage: u32,
    /// Gateway lifecycle and private ingress.
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// Connection and active-chat resource limits.
    #[serde(default)]
    pub connections: ConnectionPolicy,
    /// Operator-controlled pairing policy.
    #[serde(default)]
    pub auth: crate::auth::AuthConfig,
    /// Computer runtime and desktop launch options.
    #[serde(default)]
    pub computer: crate::computer_runtime::ComputerConfig,
    /// Model network and retry policy.
    #[serde(default)]
    pub model_transport: mobius::backend::model::ModelTransportSettings,
    /// Host execution policy independent of Bot permissions.
    #[serde(default)]
    pub execution: crate::sandbox::ExecutionConfig,
    /// Explicit outbound collectors.
    #[serde(default)]
    pub telemetry: crate::telemetry::TelemetryConfig,
    /// The listen.
    pub listen: SocketAddr,
    /// The TLS.
    pub tls: Option<TlsConfig>,
    /// The cloudflare.
    pub cloudflare: Option<CloudflareConfig>,
    /// Own a persistent headed browser and, on Linux, a private virtual desktop.
    #[serde(default)]
    pub desktop_enabled: bool,
    /// The möbius composition new möbius Bots start from.
    pub bot_defaults: Option<VersionedAgentConfig<AgentComposition>>,
    /// Absence inherits the operator default. An explicit empty table means Off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_routing: Option<auto_routing::Values>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_dictation: Option<DictationTarget>,
    pub(crate) configured_providers: BTreeMap<String, ConfiguredProvider>,
    pub(crate) installed_extensions:
        BTreeMap<Arc<str>, crate::harness::mobius::extensions::InstalledExtension>,
}

/// One durable provider selection and its gateway model and reasoning catalogs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredProvider {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) image_defaults: BTreeMap<String, mobius::backend::model::ImageDefaults>,
    pub(crate) selection: ProviderConfig,
    pub(crate) label: String,
    pub(crate) tint: ProviderTint,
    #[serde(default)]
    pub(crate) models: Vec<ModelPreset>,
    /// Nonempty explicit IDs replace the provider's built-in image presets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) image_model_ids: Vec<String>,
    /// Omission uses the provider catalog; an empty list disables image generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) image_models: Option<Vec<mobius::backend::model::provider::MediaModelPreset>>,
    /// Omission uses the provider catalog; an empty list disables live voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) voice_models: Option<Vec<mobius::backend::model::provider::MediaModelPreset>>,
    /// Each model group shares its API operation under the provider origin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) group_endpoints: Vec<crate::wire::GroupEndpointOverride>,
    /// Dictation models this setup serves, on providers with a dictations endpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dictation_model_ids: Vec<String>,
    /// Decision models this setup serves, on providers with a decisions endpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) decision_model_ids: Vec<String>,
    /// Credential and usage limits are supplied by the gateway operator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) operator_managed: bool,
}

impl ConfiguredProvider {
    /// Checks settings that affect inference, independent of the display name and tint.
    pub(crate) fn same_routes(&self, other: &Self) -> bool {
        self.selection == other.selection
            && self.models == other.models
            && self.image_model_ids == other.image_model_ids
            && self.image_models == other.image_models
            && self.image_defaults == other.image_defaults
            && self.voice_models == other.voice_models
            && self.group_endpoints == other.group_endpoints
            && self.dictation_model_ids == other.dictation_model_ids
            && self.decision_model_ids == other.decision_model_ids
    }
}

#[derive(Clone)]
pub(crate) struct ProviderRegistration {
    pub(crate) image_defaults: Option<BTreeMap<String, mobius::backend::model::ImageDefaults>>,
    pub(crate) selection: ProviderConfig,
    pub(crate) label: Option<String>,
    pub(crate) tint: Option<ProviderTint>,
    pub(crate) models: Vec<ConfiguredModel>,
    pub(crate) image_model_ids: Option<Vec<String>>,
    pub(crate) dictation_model_ids: Option<Vec<String>>,
    pub(crate) voice_models: Option<Vec<mobius::backend::model::provider::MediaModelPreset>>,
    pub(crate) group_endpoints: Option<Vec<crate::wire::GroupEndpointOverride>>,
    pub(crate) decision_model_ids: Option<Vec<String>>,
    pub(crate) operator_managed: bool,
}

/// Chat ownership and workspace, independent of Bot configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatSpec {
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) attached_folders: Vec<PathBuf>,
    pub(crate) bot_id: Arc<str>,
    /// Memory for this chat, overriding its Bot's setting; `None` follows the Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory: Option<bool>,
    /// A chat read back from its checkpoint is listed.
    #[serde(skip, default = "listed")]
    pub(crate) catalog_visible: bool,
}

const fn listed() -> bool {
    true
}

impl Default for AgentComposition {
    fn default() -> Self {
        Self::defaults_with_ceilings(mobius::middleware::subagents::SubagentCeilings::default())
    }
}

impl AgentComposition {
    #[expect(
        clippy::expect_used,
        reason = "the embedded default provider manifest always lists a web-search mode"
    )]
    pub(crate) fn defaults_with_ceilings(
        ceilings: mobius::middleware::subagents::SubagentCeilings,
    ) -> Self {
        let provider = default_provider();
        let model = provider.default_model().and_then(|id| provider.model(id));
        let mut middleware = crate::harness::mobius::middleware_manifest::default_config(ceilings);
        middleware.set_setting(
            mobius::backend::sandbox::MANIFEST.id,
            "approval_policy",
            Some(mobius::protocol::FrontendSettingValue::String(
                "full_access".into(),
            )),
        );
        Self {
            provider: ProviderConfig {
                instance: provider.id().into(),
                provider: provider.id().into(),
                model: model.map_or_else(String::new, |model| model.id.as_str().into()),
                base_url: Some(provider.default_base_url().share()),
                endpoint_auth: ProviderEndpointAuth::ProviderDefault,
                reasoning_effort: model
                    .and_then(|model| model.default_reasoning.as_deref())
                    .map(Into::into),
                service_tier: None,
                web_search: *provider
                    .web_search()
                    .first()
                    .expect("default provider web-search manifest"),
                tool_discovery: None,
            },
            middleware,
            extensions: BTreeSet::new(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.into(),
            max_model_steps: DEFAULT_MAX_MODEL_STEPS as u64,
        }
    }
}

/// Locks the configuration shared by the running gateway.
pub(crate) fn lock(shared: &Mutex<GatewayConfig>) -> Result<MutexGuard<'_, GatewayConfig>> {
    shared
        .lock()
        .map_err(crate::poisoned("gateway configuration"))
}

impl GatewayConfig {
    /// Builds validated machine-wide settings and Bot-creation defaults.
    /// # Errors
    ///
    /// Returns an error if configuration is invalid or a required resource cannot be initialized.
    pub fn new(listen: SocketAddr, tls: Option<TlsConfig>) -> Result<Self> {
        Ok(Self::defaults(listen, tls, None).validated()?.into_inner())
    }

    /// Default settings, checked by the caller.
    fn defaults(
        listen: SocketAddr,
        tls: Option<TlsConfig>,
        cloudflare: Option<CloudflareConfig>,
    ) -> Self {
        Self {
            storage: STORAGE,
            runtime: Default::default(),
            connections: Default::default(),
            auth: Default::default(),
            computer: Default::default(),
            model_transport: Default::default(),
            execution: Default::default(),
            telemetry: Default::default(),
            listen,
            tls,
            cloudflare,
            desktop_enabled: false,
            bot_defaults: None,
            auto_routing: None,
            default_dictation: None,
            configured_providers: BTreeMap::new(),
            installed_extensions: BTreeMap::new(),
        }
    }

    /// Checks this configuration once so it can be saved.
    /// # Errors
    ///
    /// Returns an error if the supplied value is invalid.
    pub fn validated(self) -> Result<ValidatedGatewayConfig> {
        self.validate()?;
        Ok(ValidatedGatewayConfig(self))
    }

    /// Registers one configured provider and establishes the first Bot defaults.
    #[cfg(test)]
    pub(crate) fn registering_provider(
        &self,
        selection: ProviderConfig,
        label: String,
        tint: ProviderTint,
        models: Vec<ConfiguredModel>,
        image_model_ids: Vec<String>,
    ) -> Result<Self> {
        self.registering_configured(
            ProviderRegistration {
                image_defaults: None,
                selection,
                label: Some(label),
                tint: Some(tint),
                models,
                image_model_ids: Some(image_model_ids),
                dictation_model_ids: None,
                voice_models: None,
                group_endpoints: None,
                decision_model_ids: None,
                operator_managed: false,
            },
            false,
        )
        .map(ValidatedGatewayConfig::into_inner)
    }

    /// Registers one provider setup and establishes the first Bot defaults.
    pub(crate) fn registering_configured(
        &self,
        mut configured: ProviderRegistration,
        preserve_selection: bool,
    ) -> Result<ValidatedGatewayConfig> {
        let definition = provider(&configured.selection.provider)?;
        if let Some(current) = self
            .configured_providers
            .get(&configured.selection.instance)
            && current.selection.provider != configured.selection.provider
        {
            return Err(Error::Invalid(format!(
                "provider instance `{}` already belongs to `{}`",
                configured.selection.instance, current.selection.provider
            )));
        }
        let mut next = self.clone(); // rules-allow: staged copy; the caller keeps the current value until the new one is published
        let mut previous = next
            .configured_providers
            .remove(&configured.selection.instance);
        if let Some(previous) = &mut previous {
            if preserve_selection {
                configured.selection.model = std::mem::take(&mut previous.selection.model);
                configured.selection.reasoning_effort = previous.selection.reasoning_effort.take();
                configured.selection.web_search = previous.selection.web_search;
                configured.label = None;
                configured.tint = None;
                configured.models.clear();
                configured.image_model_ids = None;
                configured.dictation_model_ids = None;
                configured.voice_models = None;
                configured.group_endpoints = None;
                configured.image_defaults = None;
                configured.decision_model_ids = None;
            }
            if configured.selection.tool_discovery.is_none() {
                configured.selection.tool_discovery = previous.selection.tool_discovery;
            }
        }
        let label = configured
            .label
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|previous| std::mem::take(&mut previous.label))
            })
            .unwrap_or_else(|| definition.label().to_owned());
        let tint = configured
            .tint
            .or_else(|| previous.as_ref().map(|previous| previous.tint))
            .unwrap_or_default();
        let image_model_ids = configured
            .image_model_ids
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|previous| std::mem::take(&mut previous.image_model_ids))
            })
            .unwrap_or_default();
        let dictation_model_ids = configured
            .dictation_model_ids
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|previous| std::mem::take(&mut previous.dictation_model_ids))
            })
            .unwrap_or_default();
        let decision_model_ids = configured
            .decision_model_ids
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|previous| std::mem::take(&mut previous.decision_model_ids))
            })
            .unwrap_or_default();
        let image_defaults = configured
            .image_defaults
            .take()
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|p| std::mem::take(&mut p.image_defaults))
            })
            .unwrap_or_default();
        let image_models = previous
            .as_mut()
            .and_then(|previous| previous.image_models.take());
        let group_endpoints = configured
            .group_endpoints
            .or_else(|| {
                previous
                    .as_mut()
                    .map(|stored| std::mem::take(&mut stored.group_endpoints))
            })
            .unwrap_or_default();
        let voice_models = configured.voice_models.or_else(|| {
            previous
                .as_mut()
                .and_then(|stored| stored.voice_models.take())
        });
        let operator_managed = configured.operator_managed
            || previous
                .as_ref()
                .is_some_and(|previous| previous.operator_managed);
        let selection = &configured.selection;
        if !selection.model.is_empty() {
            definition.build_config_is_valid(
                &selection.model,
                selection.reasoning_effort.as_deref(),
                selection.web_search,
            )?;
        }
        let default_selection = (self.bot_defaults.is_none() && !selection.model.is_empty())
            .then(|| configured.selection.clone()); // rules-allow: Bot defaults hold their own copy of the first selection
        let models = if configured.selection.model.is_empty() && configured.models.is_empty() {
            Vec::new()
        } else if configured.models.is_empty() {
            previous.map_or_else(
                || {
                    if definition.locked_models() || configured.selection.model.is_empty() {
                        Vec::new()
                    } else if !definition.models().is_empty() {
                        definition.models().to_vec()
                    } else {
                        provider_catalog::prepare_configured_models(
                            definition,
                            vec![ConfiguredModel {
                                id: configured.selection.model.clone(), // rules-allow: the catalog entry and the selection each own the model ID
                                ..Default::default()
                            }],
                            Vec::new(),
                        )
                    }
                },
                |previous| previous.models,
            )
        } else {
            provider_catalog::prepare_configured_models(
                definition,
                configured.models,
                previous.map_or_else(Vec::new, |previous| previous.models),
            )
        };
        let entry = ConfiguredProvider {
            image_defaults,
            selection: configured.selection,
            label,
            tint,
            models,
            image_model_ids,
            image_models,
            voice_models,
            group_endpoints,
            dictation_model_ids,
            decision_model_ids,
            operator_managed,
        };
        validate_configured_provider(&entry)?;
        next.configured_providers.insert(
            entry.selection.instance.clone(), // rules-allow: the map key and the stored selection each own the instance ID
            entry,
        );
        if let Some(selection) = default_selection {
            let config = AgentComposition {
                provider: selection,
                ..AgentComposition::defaults_with_ceilings(next.execution.subagent_ceilings)
            };
            next.bot_defaults = Some(VersionedAgentConfig {
                revision: 1,
                config,
            });
        }
        next.validate_catalog()?;
        Ok(ValidatedGatewayConfig(next))
    }

    /// Removes one non-default provider and lets middleware inherit the primary model.
    pub(crate) fn removing_provider(&self, instance: &str) -> Result<ValidatedGatewayConfig> {
        if !self.configured_providers.contains_key(instance) {
            return Err(Error::Invalid(format!(
                "provider instance `{instance}` is not configured"
            )));
        }
        if self
            .bot_defaults
            .as_ref()
            .is_some_and(|default| default.config.provider.instance == instance)
        {
            return Err(Error::Invalid(
                "choose another provider for Bot defaults before removing this provider".into(),
            ));
        }
        let mut next = self.clone(); // rules-allow: staged copy; the caller keeps the current value until the new one is published
        next.configured_providers.remove(instance);
        if let Some(mut default) = next.bot_defaults.take() {
            if clear_missing_model_routes(&mut default.config, &next.configured_providers)? {
                default.revision = default
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| Error::Internal("configuration revision overflow".into()))?;
            }
            next.bot_defaults = Some(default);
        }
        next.validate_catalog()?;
        Ok(ValidatedGatewayConfig(next))
    }

    /// Replaces only the defaults copied into future chats.
    pub(crate) fn replacing_bot_defaults(
        &self,
        expected_revision: u64,
        composition: AgentComposition,
    ) -> Result<ValidatedGatewayConfig> {
        let current = self
            .bot_defaults
            .as_ref()
            .ok_or_else(|| Error::Invalid("configure a provider before saving defaults".into()))?;
        if current.revision != expected_revision {
            return Err(Error::Invalid(format!(
                "configuration revision changed from {expected_revision} to {}",
                current.revision
            )));
        }
        let mut next = self.clone(); // rules-allow: staged copy; the caller keeps the current value until the new one is published
        next.bot_defaults = Some(VersionedAgentConfig {
            revision: current
                .revision
                .checked_add(1)
                .ok_or_else(|| Error::Internal("configuration revision overflow".into()))?,
            config: composition,
        });
        next.validate_bot_defaults()?;
        Ok(ValidatedGatewayConfig(next))
    }

    pub(crate) fn auto_routing(&self) -> &auto_routing::Values {
        self.auto_routing
            .as_ref()
            .unwrap_or_else(|| &auto_routing::OPERATOR_DEFAULT)
    }

    pub(crate) fn replacing_dictation(
        &self,
        route: Option<DictationTarget>,
    ) -> ValidatedGatewayConfig {
        let mut next = self.clone(); // rules-allow: stage the setting until durable publication succeeds
        next.default_dictation = route;
        ValidatedGatewayConfig(next)
    }

    /// Replaces how new chats left on Auto are routed.
    pub(crate) fn replacing_auto_routing(
        &self,
        values: auto_routing::Values,
    ) -> Result<ValidatedGatewayConfig> {
        let mut next = self.clone(); // rules-allow: staged copy; the caller keeps the current value until the new one is published
        next.auto_routing = Some(values);
        next.validated()
    }

    /// Validates every persisted trust-boundary field.
    /// # Errors
    ///
    /// Returns an error if the supplied value is invalid.
    pub fn validate(&self) -> Result<()> {
        if self.storage != STORAGE {
            return Err(Error::Invalid(format!(
                "gateway config uses storage-{}; expected storage-{STORAGE}",
                self.storage
            )));
        }
        self.telemetry.validate()?;
        self.runtime.validate()?;
        self.connections.validate()?;
        self.auth.validate()?;
        self.computer.validate()?;
        self.execution.validate()?;
        auto_routing::validate(self.auto_routing(), None)?;
        if let Some(ingress) = self.runtime.ingress
            && (ingress == self.listen
                || ingress.port() == 0
                || self.tls.is_some()
                || self.cloudflare.is_some())
        {
            return Err(Error::Invalid(
                "ingress must differ from listen and cannot use TLS or Cloudflare".into(),
            ));
        }
        if self.listen.port() == 0 {
            return Err(Error::Invalid(
                "gateway listen port must be greater than zero".into(),
            ));
        }
        match (&self.tls, self.listen.ip().is_loopback()) {
            (None, false) => {
                return Err(Error::Invalid(
                    "non-loopback gateway listeners require a TLS certificate and private key"
                        .into(),
                ));
            }
            (Some(tls), _) => tls.validate()?,
            (None, true) => {}
        }
        if self.cloudflare.is_some() && (!self.listen.ip().is_loopback() || self.tls.is_some()) {
            return Err(Error::Invalid(
                "Cloudflare gateways require a plaintext loopback listener".into(),
            ));
        }
        if let Some(cloudflare) = &self.cloudflare {
            cloudflare.validate()?;
        }
        for (instance, configured) in &self.configured_providers {
            if instance != &configured.selection.instance {
                return Err(Error::Invalid(format!(
                    "configured provider key `{instance}` does not match `{}`",
                    configured.selection.instance
                )));
            }
            validate_configured_provider(configured)?;
        }
        crate::harness::mobius::extensions::validate_installed(&self.installed_extensions)?;
        self.validate_catalog()
    }

    /// Checks what a provider change can invalidate: the chat-provider invariant, the
    /// custom route count, and the Bot defaults.
    fn validate_catalog(&self) -> Result<()> {
        let has_chat = self
            .configured_providers
            .values()
            .any(|configured| !configured.selection.model.is_empty());
        if self.bot_defaults.is_some() != has_chat {
            return Err(Error::Invalid(
                "Bot defaults must exist exactly when a chat provider is configured".into(),
            ));
        }
        validate_custom_model_route_count(&self.configured_providers)?;
        self.validate_bot_defaults()
    }

    /// Checks the Bot defaults against the configured providers.
    fn validate_bot_defaults(&self) -> Result<()> {
        if let Some(default) = &self.bot_defaults {
            if default.revision == 0 {
                return Err(Error::Invalid(
                    "configuration revision must be positive".into(),
                ));
            }
            validate_agent_composition_with_ceilings(
                &default.config,
                self.execution.subagent_ceilings,
            )?;
            let selection = &default.config.provider;
            let configured = self
                .configured_providers
                .get(&selection.instance)
                .ok_or_else(|| {
                    Error::Invalid("provider selection must use a configured provider entry".into())
                })?;
            validate_configured_provider_selection(configured, selection)?;
            for (middleware, setting, route) in
                crate::harness::mobius::middleware_manifest::configured_model_routes(
                    &default.config.middleware,
                )
            {
                if !provider_catalog::configured_route_exists(&self.configured_providers, route)? {
                    return Err(Error::Invalid(format!(
                        "Bot default middleware setting `{middleware}.{setting}` is not a configured model route"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// A gateway configuration that passed [`GatewayConfig::validate`]; only it can be saved.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedGatewayConfig(GatewayConfig);

impl ValidatedGatewayConfig {
    /// Returns the configuration; further edits must be validated again before saving.
    #[must_use]
    pub fn into_inner(self) -> GatewayConfig {
        self.0
    }
}

impl std::ops::Deref for ValidatedGatewayConfig {
    type Target = GatewayConfig;

    fn deref(&self) -> &GatewayConfig {
        &self.0
    }
}

impl ChatSpec {
    pub(crate) fn for_bot(
        workspace: &Path,
        bot: &crate::wire::BotRecord,
        state_dir: &Path,
        tls: Option<&TlsConfig>,
    ) -> Result<Self> {
        Ok(Self {
            workspace: Some(validate_chat_workspace(workspace, state_dir, tls)?.into_path()),
            attached_folders: Vec::new(),
            bot_id: Arc::clone(&bot.id),
            memory: None,
            catalog_visible: true,
        })
    }

    pub(crate) fn from_metadata(
        metadata: &BTreeMap<String, Value>,
        bots: &crate::bots::BotStore,
        state_dir: &Path,
        tls: Option<&TlsConfig>,
    ) -> Result<Self> {
        Self::from_metadata_if_present(metadata, bots, state_dir, tls)?.ok_or_else(|| {
            Error::Internal("chat checkpoint has no gateway runtime configuration".into())
        })
    }

    pub(crate) fn from_metadata_if_present(
        metadata: &BTreeMap<String, Value>,
        bots: &crate::bots::BotStore,
        state_dir: &Path,
        tls: Option<&TlsConfig>,
    ) -> Result<Option<Self>> {
        let Some(value) = metadata.get(CHAT_SPEC_METADATA_KEY) else {
            return Ok(None);
        };
        let mut spec = Self::deserialize(value)?;
        bots.require_bot(&spec.bot_id)?;
        spec.attached_folders.retain(|folder| folder.is_dir());
        spec.validate(state_dir, tls)?;
        Ok(Some(spec))
    }

    pub(crate) fn metadata(&self) -> Result<BTreeMap<String, Value>> {
        Ok(BTreeMap::from([(
            CHAT_SPEC_METADATA_KEY.into(),
            serde_json::to_value(self)?,
        )]))
    }

    pub(crate) fn persistent(bot: &crate::wire::BotRecord) -> Self {
        Self {
            workspace: None,
            attached_folders: Vec::new(),
            bot_id: Arc::clone(&bot.id),
            memory: None,
            catalog_visible: true,
        }
    }

    /// Private execution cwd, independent of the logical project shown to clients.
    pub(crate) fn execution_root(
        &self,
        state_dir: &Path,
        tls: Option<&TlsConfig>,
    ) -> Result<PathBuf> {
        if let Some(workspace) = &self.workspace {
            return Ok(workspace.clone()); // rules-allow: the caller owns the resolved execution root
        }
        let root = state_dir.with_extension("workspaces").join(&*self.bot_id);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, mobius::owner_only::dir())?;
        Ok(validate_chat_workspace(&root, state_dir, tls)?.into_path())
    }

    #[must_use]
    pub(crate) fn workspace_info(&self) -> Option<WorkspaceInfo> {
        self.workspace.as_ref().map(|path| WorkspaceInfo {
            id: workspace_id(path),
            path: path.clone(), // rules-allow: workspace info is sent to clients
        })
    }

    pub(crate) fn with_attached_folder(
        &self,
        folder: &Path,
        state_dir: &Path,
        tls: Option<&TlsConfig>,
    ) -> Result<Option<Self>> {
        let workspace = self.workspace.as_ref().ok_or_else(|| {
            Error::Invalid(
                "Persistent Chat has no project; open a project chat to attach folders".into(),
            )
        })?;
        let folder = validate_chat_workspace(folder, state_dir, tls)?.into_path();
        if &folder == workspace || self.attached_folders.contains(&folder) {
            return Ok(None);
        }
        if self.attached_folders.len() == MAX_ATTACHED_FOLDERS {
            return Err(Error::Invalid(format!(
                "a chat cannot attach more than {MAX_ATTACHED_FOLDERS} folders"
            )));
        }
        let mut next = self.clone(); // rules-allow: staged copy; the caller keeps the current value until the new one is published
        next.attached_folders.push(folder);
        Ok(Some(next))
    }

    /// This chat with `memory` as its override, or `None` when that is already the override.
    pub(crate) fn with_memory(&self, memory: Option<bool>) -> Option<Self> {
        (self.memory != memory).then(|| Self {
            memory,
            ..self.clone() // rules-allow: staged copy; the caller keeps the current value until the new one is published
        })
    }

    fn validate(&self, state_dir: &Path, tls: Option<&TlsConfig>) -> Result<()> {
        if self.bot_id.is_empty() {
            return Err(Error::Internal("chat Bot ownership is invalid".into()));
        }
        if let Some(path) = &self.workspace {
            let workspace = validate_chat_workspace(path, state_dir, tls)?;
            if *workspace != **path {
                return Err(Error::Internal(
                    "chat workspace must use its canonical path".into(),
                ));
            }
        } else if !self.attached_folders.is_empty() {
            return Err(Error::Invalid(
                "project-free chats cannot attach folders".into(),
            ));
        }
        if self.attached_folders.len() > MAX_ATTACHED_FOLDERS {
            return Err(Error::Invalid(format!(
                "a chat cannot attach more than {MAX_ATTACHED_FOLDERS} folders"
            )));
        }
        let mut folders = self.workspace.iter().collect::<BTreeSet<_>>();
        for attached in &self.attached_folders {
            let workspace = validate_chat_workspace(attached, state_dir, tls)?;
            if *workspace != **attached {
                return Err(Error::Internal(
                    "attached folders must use canonical paths".into(),
                ));
            }
            if !folders.insert(attached) {
                return Err(Error::Internal("chat folders must be unique".into()));
            }
        }
        Ok(())
    }
}

fn clear_missing_model_routes(
    composition: &mut AgentComposition,
    providers: &BTreeMap<String, ConfiguredProvider>,
) -> Result<bool> {
    let mut removed = Vec::new();
    for (middleware, setting, route) in
        crate::harness::mobius::middleware_manifest::configured_model_routes(
            &composition.middleware,
        )
    {
        if !provider_catalog::configured_route_exists(providers, route)? {
            removed.push((middleware.to_owned(), setting.to_owned()));
        }
    }
    let changed = !removed.is_empty();
    for (middleware, setting) in removed {
        composition
            .middleware
            .set_setting(middleware, setting, None);
    }
    Ok(changed)
}

impl TlsConfig {
    pub(crate) fn private_keys(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.private_key.as_path()).chain(
            self.webhook
                .as_ref()
                .map(|identity| identity.private_key.as_path()),
        )
    }

    fn validate(&self) -> Result<()> {
        let webhook = self.webhook.as_ref().map(|identity| {
            [
                ("webhook TLS certificate", &identity.certificate),
                ("webhook TLS private key", &identity.private_key),
            ]
        });
        for (name, path) in [
            ("TLS certificate", &self.certificate),
            ("TLS private key", &self.private_key),
        ]
        .into_iter()
        .chain(webhook.into_iter().flatten())
        {
            if !path.is_absolute() || !path.is_file() {
                return Err(Error::Invalid(format!(
                    "{name} must be an existing absolute file"
                )));
            }
        }
        Ok(())
    }
}

/// A named Cloudflare Tunnel whose hostname and token were checked at input.
pub struct NamedTunnel {
    cloudflare: CloudflareConfig,
    token: String,
}

impl NamedTunnel {
    /// Normalizes the hostname and trims the token, rejecting either when invalid.
    /// # Errors
    ///
    /// Returns an error if the hostname or token is invalid.
    pub fn new(hostname: &str, token: &str) -> Result<Self> {
        Ok(Self {
            cloudflare: CloudflareConfig::named(hostname)?,
            token: validate_cloudflare_token(token)?.into(),
        })
    }

    /// Returns the normalized public hostname.
    #[must_use]
    pub fn hostname(&self) -> &str {
        self.cloudflare.hostname().unwrap_or_default()
    }

    pub(crate) fn into_parts(self) -> (CloudflareConfig, String) {
        (self.cloudflare, self.token)
    }
}

impl std::fmt::Debug for NamedTunnel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NamedTunnel")
            .field("hostname", &self.hostname())
            .field("token", &"[redacted]")
            .finish()
    }
}

impl CloudflareConfig {
    /// Validates and normalizes a stable public hostname.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn named(hostname: &str) -> Result<Self> {
        let hostname = hostname.trim().to_ascii_lowercase();
        let config = Self::Named { hostname };
        config.validate()?;
        Ok(config)
    }

    /// Returns the stable endpoint when one exists before startup.
    #[must_use]
    pub fn endpoint(&self) -> Option<String> {
        self.hostname().map(|hostname| format!("wss://{hostname}"))
    }

    /// Returns the stable hostname when this is a named tunnel.
    #[must_use]
    pub fn hostname(&self) -> Option<&str> {
        match self {
            Self::Quick => None,
            Self::Named { hostname } => Some(hostname),
        }
    }

    fn validate(&self) -> Result<()> {
        if let Self::Named { hostname } = self
            && (hostname.len() > MAX_HOSTNAME_BYTES
                || !hostname.is_ascii()
                || hostname != &hostname.to_ascii_lowercase()
                || !hostname.contains('.')
                || !hostname.split('.').all(crate::hostnames::valid_label))
        {
            return Err(invalid_cloudflare_hostname());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_provider(instance: &str, provider: &str, model: &str) -> ProviderConfig {
    ProviderConfig {
        instance: instance.into(),
        provider: provider.into(),
        model: model.into(),
        base_url: None,
        endpoint_auth: ProviderEndpointAuth::ProviderDefault,
        tool_discovery: None,
        service_tier: None,
        reasoning_effort: None,
        web_search: mobius::backend::model::provider::HostedWebSearch::Off,
    }
}

/// Executable assets live beside the sandbox-masked state directory.
pub(crate) fn resource_directory(state_dir: &Path, suffix: &str) -> PathBuf {
    let mut name = state_dir
        .file_name()
        .unwrap_or_else(|| "mobius".as_ref())
        .to_os_string();
    name.push(suffix);
    state_dir.with_file_name(name)
}

#[cfg(test)]
mod tests;
