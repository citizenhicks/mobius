//! Gateway composition registry for core-owned middleware manifests.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use mobius::backend::sandbox::ApprovalPolicy;
use mobius::middleware::manifest::{MiddlewareManifest, MiddlewareSettingManifest, ModelCatalogs};
use mobius::middleware::subagents::{SubagentCeilings, SubagentLimits};
use mobius::middleware::tools::ToolMode;
use mobius::protocol::{ActiveMessageDelivery, FrontendSettingValue, MiddlewareFeature};

use crate::wire::MiddlewareConfig;
use crate::{Error, Result};

#[derive(Clone, Copy)]
pub(crate) enum BuiltinMiddleware {
    Sandbox,
    Attachments,
    Artifacts,
    IntelligentUi,
    ImageGeneration,
    Tools,
    Instructions,
    Extensions,
    Tasks,
    Questions,
    Clock,
    Subagents,
    Messages,
    Voice,
    Compaction,
    ComputerControl,
    Memory,
    Sessions,
    PersistentChat,
}

pub(crate) struct MiddlewareRegistration {
    pub(crate) kind: BuiltinMiddleware,
    pub(crate) manifest: &'static MiddlewareManifest,
}

impl MiddlewareRegistration {
    /// Returns settings bounded by the operator's ceilings.
    fn settings(&self, ceilings: SubagentCeilings) -> Cow<'static, [MiddlewareSettingManifest]> {
        match self.kind {
            BuiltinMiddleware::Subagents => Cow::Owned(ceilings.settings()),
            _ => Cow::Borrowed(self.manifest.settings),
        }
    }
}

pub(crate) static MIDDLEWARE: std::sync::LazyLock<[MiddlewareRegistration; 19]> =
    std::sync::LazyLock::new(|| {
        [
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Sandbox,
                manifest: &mobius::backend::sandbox::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Attachments,
                manifest: &mobius::middleware::attachments::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Artifacts,
                manifest: &mobius::middleware::artifacts::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::IntelligentUi,
                manifest: &mobius::middleware::intelligent_ui::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::ImageGeneration,
                manifest: &mobius::middleware::image_generation::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Tools,
                manifest: &mobius::middleware::tools::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Instructions,
                manifest: &mobius::middleware::instructions::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Extensions,
                manifest: &mobius::middleware::extensions::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Questions,
                manifest: &mobius::middleware::questions::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Tasks,
                manifest: &mobius::middleware::tasks::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Clock,
                manifest: &mobius::middleware::clock::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Subagents,
                manifest: &mobius::middleware::subagents::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Messages,
                manifest: &mobius::middleware::messages::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Voice,
                manifest: &mobius::middleware::voice::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::ComputerControl,
                manifest: &mobius::middleware::computer_control::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Compaction,
                manifest: &mobius::middleware::compaction::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Memory,
                manifest: &mobius::middleware::memory::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::PersistentChat,
                manifest: &crate::harness::mobius::persistent_chat::MANIFEST,
            },
            MiddlewareRegistration {
                kind: BuiltinMiddleware::Sessions,
                manifest: &mobius::middleware::sessions::MANIFEST,
            },
        ]
    });

pub(crate) fn features(
    catalogs: ModelCatalogs<'_>,
    ceilings: SubagentCeilings,
) -> Vec<MiddlewareFeature> {
    MIDDLEWARE
        .iter()
        .map(|entry| {
            let settings = entry.settings(ceilings);
            let mut feature = MiddlewareManifest {
                settings: &[],
                ..*entry.manifest
            }
            .feature(catalogs);
            feature.settings = settings
                .iter()
                .map(|setting| setting.schema(catalogs))
                .collect();
            feature
        })
        .collect()
}

pub(crate) fn default_config(ceilings: SubagentCeilings) -> MiddlewareConfig {
    let mut config = MiddlewareConfig {
        enabled: BTreeSet::new(),
        settings: BTreeMap::new(),
    };
    for entry in MIDDLEWARE.iter() {
        let manifest = entry.manifest;
        if !manifest.required {
            config.set_enabled(manifest.id, manifest.default_enabled);
        }
        for setting in entry.settings(ceilings).iter() {
            config.set_setting(manifest.id, setting.id(), setting.default_value());
        }
    }
    config
}

pub(crate) fn validate(config: &MiddlewareConfig, ceilings: SubagentCeilings) -> Result<()> {
    let features = features(ModelCatalogs::default(), ceilings);
    for id in config.entries() {
        if let Some(policy) = config.disabled_by(&features, id) {
            return Err(Error::Invalid(format!(
                "middleware `{id}` is incompatible with the selected `{policy}` policy"
            )));
        }
    }
    for id in config.entries() {
        let manifest = definition(id)?.manifest;
        if manifest.required {
            return Err(Error::Invalid(format!(
                "required middleware `{id}` cannot be configured"
            )));
        }
    }
    for (middleware_id, settings) in &config.settings {
        let manifest = definition(middleware_id)?.manifest;
        if manifest.settings.is_empty() {
            return Err(Error::Invalid(format!(
                "middleware `{middleware_id}` has no settings"
            )));
        }
        for setting_id in settings.keys() {
            if !manifest
                .settings
                .iter()
                .any(|setting| setting.id() == setting_id)
            {
                return Err(Error::Invalid(format!(
                    "unknown setting `{middleware_id}.{setting_id}`"
                )));
            }
        }
    }
    for entry in MIDDLEWARE.iter() {
        let settings = entry.settings(ceilings);
        for setting in settings.iter() {
            setting.validate(
                entry.manifest.id,
                config.setting(entry.manifest.id, setting.id()),
            )?;
        }
    }
    subagent_limits(config, ceilings)?;
    Ok(())
}

pub(crate) fn validate_choices(
    config: &MiddlewareConfig,
    catalogs: ModelCatalogs<'_>,
) -> Result<()> {
    for entry in MIDDLEWARE.iter() {
        for setting in entry.manifest.settings {
            setting.validate_choice(
                entry.manifest.id,
                config.setting(entry.manifest.id, setting.id()),
                catalogs,
            )?;
        }
    }
    Ok(())
}

/// Clears model-catalog choices the gateway no longer advertises, so a copied default does
/// not block a new Bot over a setting its user never chose; the setting falls back to its
/// default.
pub(crate) fn drop_unadvertised_choices(
    config: &mut MiddlewareConfig,
    catalogs: ModelCatalogs<'_>,
) {
    for entry in MIDDLEWARE.iter() {
        for setting in entry.manifest.settings {
            let value = config.setting(entry.manifest.id, setting.id());
            if setting
                .validate_choice(entry.manifest.id, value, catalogs)
                .is_err()
            {
                config.set_setting(entry.manifest.id, setting.id(), None);
            }
        }
    }
}

pub(crate) fn configured_model_routes(
    config: &MiddlewareConfig,
) -> Vec<(&'static str, &'static str, &str)> {
    MIDDLEWARE
        .iter()
        .flat_map(|entry| {
            entry.manifest.settings.iter().filter_map(|setting| {
                if !setting.uses_model_routes() {
                    return None;
                }
                let FrontendSettingValue::String(route) =
                    config.setting(entry.manifest.id, setting.id())?
                else {
                    return None;
                };
                Some((entry.manifest.id, setting.id(), route.as_str()))
            })
        })
        .collect()
}

/// A möbius composition's middleware settings, parsed once when the composition is validated
/// or read back from disk.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MobiusSettings {
    pub(crate) approval_policy: ApprovalPolicy,
    /// The voice route; `None` uses the default voice.
    pub(crate) voice_model: Option<Arc<str>>,
    pub(crate) message_delivery: ActiveMessageDelivery,
    pub(crate) max_pending_messages: NonZeroUsize,
    pub(crate) tool_output_bytes: NonZeroUsize,
    pub(crate) background_commands: NonZeroUsize,
    pub(crate) tool_mode: ToolMode,
    pub(crate) repeat_warning_calls: NonZeroUsize,
    pub(crate) repeat_stop_calls: NonZeroUsize,
    /// The subagents' default model route; `None` keeps the parent's.
    pub(crate) subagent_model_route: Option<Arc<str>>,
    pub(crate) session_page_size: NonZeroUsize,
}

impl MobiusSettings {
    /// Parses the settings the gateway's runtime reads from `config`.
    /// # Errors
    ///
    /// Returns an error if a setting is missing, mistyped, or not a positive count.
    pub(crate) fn parse(config: &MiddlewareConfig) -> Result<Self> {
        let sandbox = mobius::backend::sandbox::MANIFEST.id;
        let messages = mobius::middleware::messages::MANIFEST.id;
        let tools = mobius::middleware::tools::MANIFEST.id;
        let required = |middleware: &str, setting: &str| {
            string_setting(config, middleware, setting)?.ok_or_else(|| {
                Error::Invalid(format!(
                    "missing middleware setting `{middleware}.{setting}`"
                ))
            })
        };
        let route = |middleware: &str, setting: &str| {
            Ok::<_, Error>(string_setting(config, middleware, setting)?.map(Arc::from))
        };
        Ok(Self {
            approval_policy: required(sandbox, "approval_policy")?.parse()?,
            voice_model: route(mobius::middleware::voice::MANIFEST.id, "model")?,
            message_delivery: required(messages, "delivery")?.parse()?,
            max_pending_messages: count_setting(config, messages, "max_pending")?,
            tool_output_bytes: count_setting(config, sandbox, "tool_output_bytes")?,
            background_commands: count_setting(config, sandbox, "background_commands")?,
            tool_mode: match string_setting(config, tools, "mode")? {
                Some(mode) => mode.parse()?,
                None => ToolMode::Direct,
            },
            repeat_warning_calls: count_setting(config, tools, "repeat_warning_calls")?,
            repeat_stop_calls: count_setting(config, tools, "repeat_stop_calls")?,
            subagent_model_route: route(mobius::middleware::subagents::MANIFEST.id, "model_route")?,
            session_page_size: count_setting(
                config,
                mobius::middleware::sessions::MANIFEST.id,
                "page_size",
            )?,
        })
    }
}

pub(crate) fn integer_setting(
    config: &MiddlewareConfig,
    middleware: &str,
    setting: &str,
) -> Result<i64> {
    match config.setting(middleware, setting) {
        Some(FrontendSettingValue::Integer(value)) => Ok(*value),
        Some(FrontendSettingValue::String(_)) => Err(setting_type(middleware, setting, "integer")),
        None => Err(Error::Invalid(format!(
            "missing integer middleware setting `{middleware}.{setting}`"
        ))),
    }
}

pub(crate) fn subagent_limits(
    config: &MiddlewareConfig,
    ceilings: SubagentCeilings,
) -> Result<SubagentLimits> {
    let value = |id| integer_setting(config, mobius::middleware::subagents::MANIFEST.id, id);
    let max_depth = u8::try_from(value("max_depth")?).map_err(|error| {
        Error::Invalid(format!(
            "subagent max depth must fit an unsigned byte: {error}"
        ))
    })?;
    let max_concurrency = usize::try_from(value("max_concurrency")?).map_err(|error| {
        Error::Invalid(format!(
            "subagent max concurrency must fit an unsigned integer: {error}"
        ))
    })?;
    let max_agents = usize::try_from(value("max_agents")?).map_err(|error| {
        Error::Invalid(format!(
            "subagent max agents must fit an unsigned integer: {error}"
        ))
    })?;
    Ok(ceilings.limits(max_depth, max_concurrency, max_agents)?)
}

fn count_setting(
    config: &MiddlewareConfig,
    middleware: &str,
    setting: &str,
) -> Result<std::num::NonZeroUsize> {
    usize::try_from(integer_setting(config, middleware, setting)?)
        .ok()
        .and_then(std::num::NonZeroUsize::new)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "middleware setting `{middleware}.{setting}` must be a positive count"
            ))
        })
}

pub(crate) fn string_setting<'a>(
    config: &'a MiddlewareConfig,
    middleware: &str,
    setting: &str,
) -> Result<Option<&'a str>> {
    match config.setting(middleware, setting) {
        Some(FrontendSettingValue::String(value)) => Ok(Some(value)),
        Some(FrontendSettingValue::Integer(_)) => Err(setting_type(middleware, setting, "string")),
        None => Ok(None),
    }
}

fn definition(id: &str) -> Result<&'static MiddlewareRegistration> {
    MIDDLEWARE
        .iter()
        .find(|entry| entry.manifest.id == id)
        .ok_or_else(|| Error::Invalid(format!("unknown middleware `{id}`")))
}

fn setting_type(middleware: &str, setting: &str, expected: &str) -> Error {
    Error::Invalid(format!(
        "middleware setting `{middleware}.{setting}` must be {expected}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_unknown_mistyped_and_inconsistent_settings() {
        let mut config = default_config(SubagentCeilings::default());
        config.set_setting("tools", "extra", Some(FrontendSettingValue::Integer(1)));
        assert!(validate(&config, SubagentCeilings::default()).is_err());

        config.set_setting("tools", "extra", None);
        config.set_setting(
            "compaction",
            "at_tokens",
            Some(FrontendSettingValue::String("50000".into())),
        );
        assert!(validate(&config, SubagentCeilings::default()).is_err());
        let mut config = default_config(SubagentCeilings::default());
        config.set_setting(
            "compaction",
            "allow_model_compaction",
            Some(FrontendSettingValue::String("invalid".into())),
        );
        assert!(validate(&config, SubagentCeilings::default()).is_err());

        let mut config = default_config(SubagentCeilings::default());
        config.set_setting(
            "subagents",
            "max_agents",
            Some(FrontendSettingValue::Integer(2)),
        );
        assert!(validate(&config, SubagentCeilings::default()).is_err());
    }

    #[test]
    fn tools_mode_defaults_to_direct_and_accepts_code_mode() {
        let mut config = default_config(SubagentCeilings::default());
        validate(&config, SubagentCeilings::default()).expect("default config validates");
        assert_eq!(
            MobiusSettings::parse(&config)
                .expect("parse default")
                .tool_mode,
            ToolMode::Direct
        );

        config.set_setting("tools", "mode", None);
        validate(&config, SubagentCeilings::default()).expect("omitted tools.mode validates");
        assert_eq!(
            MobiusSettings::parse(&config)
                .expect("parse unset")
                .tool_mode,
            ToolMode::Direct
        );

        config.set_setting(
            "tools",
            "mode",
            Some(FrontendSettingValue::String("code".into())),
        );
        validate(&config, SubagentCeilings::default()).expect("code mode validates");
        assert_eq!(
            MobiusSettings::parse(&config)
                .expect("parse code")
                .tool_mode,
            ToolMode::Code
        );

        config.set_setting(
            "tools",
            "mode",
            Some(FrontendSettingValue::String("invalid".into())),
        );
        assert!(validate(&config, SubagentCeilings::default()).is_err());
    }

    #[test]
    fn lower_subagent_ceilings_bound_explicit_values_and_reject_missing_ones() {
        let ceilings = SubagentCeilings::new(1, 2, 3).expect("small operator policy");
        let mut config = default_config(SubagentCeilings::default());
        config.settings.remove("subagents");
        assert!(validate(&config, ceilings).is_err());
        assert!(subagent_limits(&config, ceilings).is_err());
        for (id, expected) in [("max_depth", 1), ("max_concurrency", 2), ("max_agents", 3)] {
            let settings = ceilings.settings();
            let setting = settings
                .iter()
                .find(|setting| setting.id() == id)
                .expect("control");
            assert_eq!(
                setting.default_value(),
                Some(FrontendSettingValue::Integer(expected))
            );
        }
        for (id, value) in [("max_depth", 1), ("max_concurrency", 2), ("max_agents", 3)] {
            config.set_setting("subagents", id, Some(FrontendSettingValue::Integer(value)));
        }
        validate(&config, ceilings).expect("explicit values within operator bounds");
        assert_eq!(
            subagent_limits(&config, ceilings).expect("projected limits"),
            ceilings.limits(1, 2, 3).expect("limits")
        );
        config.set_setting(
            "subagents",
            "max_depth",
            Some(FrontendSettingValue::Integer(2)),
        );
        assert!(validate(&config, ceilings).is_err());
        assert!(subagent_limits(&config, ceilings).is_err());
    }
}
