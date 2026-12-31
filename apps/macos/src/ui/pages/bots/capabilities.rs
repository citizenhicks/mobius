//! Capability cards and the settings and extensions each card opens.

use super::sections::PAGE;
use super::settings::AgentScope;
use crate::ui::Workspace;
use crate::ui::pages::page_key;
use crate::ui::primitives::{
    Card, CardDetail, CardGrid, CardMark, CardSwitch, Group, Page, PageHeader, page, symbol_icon_or,
};
use crate::ui::router::PageTab;
use gpui::{Context, ParentElement as _, SharedString, Window};
use mobius::protocol::{
    FrontendSetting, FrontendSettingRequirement, FrontendSettingValue, MiddlewareFeature,
};
use mobius_gateway::wire::{AgentComposition, ExtensionKind, ExtensionRecord, ReadyPayload};
use std::rc::Rc;
use std::sync::Arc;

/// A capability whose symbol is missing or unknown to this app.
const GLYPH: &str = "hi.squaresFour";

/// Why a capability cannot be switched on, if it cannot.
fn unavailable(
    gateway: &ReadyPayload,
    config: &AgentComposition,
    feature: &MiddlewareFeature,
) -> Option<String> {
    config
        .middleware
        .disabled_by(&gateway.agent_catalog.middleware_features, &feature.id)
        .map(|label| format!("Unavailable while {label} is selected."))
}

/// The first setting another capability must have for `feature` to work, when `config`
/// does not have it; advisory only.
fn unmet_requirement<'a>(
    config: &AgentComposition,
    feature: &'a MiddlewareFeature,
) -> Option<&'a FrontendSettingRequirement> {
    feature.requires.iter().find(|requirement| {
        !matches!(
            config.middleware.setting(&requirement.middleware, &requirement.setting),
            Some(FrontendSettingValue::String(value)) if **value == *requirement.value
        )
    })
}

/// The settings a capability discloses.
fn settings(feature: &MiddlewareFeature) -> impl Iterator<Item = &FrontendSetting> {
    feature.settings.iter()
}

/// Whether a capability has rows to disclose.
fn has_details(gateway: &ReadyPayload, feature: &MiddlewareFeature) -> bool {
    settings(feature).next().is_some() || !extensions(gateway, feature).is_empty()
}

fn extensions<'a>(
    gateway: &'a ReadyPayload,
    feature: &MiddlewareFeature,
) -> Vec<&'a ExtensionRecord> {
    gateway
        .agent_catalog
        .extensions
        .iter()
        .filter(|extension| extension.capability == feature.id)
        .collect()
}

/// "Connector · 12 tools" or "Plugin · v1.2 · Hooks disabled until trusted".
pub(in crate::ui) fn extension_metadata(extension: &ExtensionRecord) -> String {
    let mut parts = vec![match extension.kind {
        ExtensionKind::Plugin => "Plugin".to_owned(),
        ExtensionKind::Skill => "Skill".to_owned(),
        ExtensionKind::Connector => match extension.auth_state {
            mobius_gateway::wire::ConnectorAuthState::Connected => "Connected".to_owned(),
            mobius_gateway::wire::ConnectorAuthState::Disconnected => "Needs sign-in".to_owned(),
            mobius_gateway::wire::ConnectorAuthState::NotRequired => "Connector".to_owned(),
        },
    }];
    if !extension.tools.is_empty() {
        parts.push(format!("{} tools", extension.tools.len()));
    }
    if extension.webhook_connected {
        parts.push("Webhook active".into());
    }
    parts.extend(extension.version.as_deref().map(str::to_owned));
    if !extension.hooks.is_empty() && !extension.hooks_trusted {
        parts.push("Hooks disabled until trusted".into());
    }
    parts.join(" · ")
}

pub(super) fn select_value<'a>(
    config: &'a AgentComposition,
    feature: &str,
    setting: &str,
) -> Option<&'a str> {
    match config.middleware.setting(feature, setting) {
        Some(FrontendSettingValue::String(value)) => Some(value),
        _ => None,
    }
}

impl Workspace {
    /// One card per capability of `scope`'s draft: its switch edits the draft, a warning
    /// says what it still needs, and it opens its own page when it has settings.
    pub(super) fn capability_cards(
        &self,
        scope: &AgentScope,
        cx: &Context<Self>,
    ) -> Option<CardGrid> {
        let draft = self.bots.drafts.get(scope)?;
        let gateway = self.client.state.gateway.as_ref()?;
        let config = draft.mobius()?;
        let bot = match scope {
            AgentScope::Defaults => None,
            AgentScope::Bot(id) => Some(id),
        };
        let mut grid = CardGrid::new();
        for feature in &gateway.agent_catalog.middleware_features {
            let enabled = feature.required || config.middleware.enabled(&feature.id);
            let blocked = unavailable(gateway, config, feature);
            let locked = feature.required || blocked.is_some() && !enabled;
            let unmet = enabled
                .then(|| unmet_requirement(config, feature))
                .flatten();
            let warning = blocked.or_else(|| unmet.map(|requirement| requirement.reason.clone())); // rules-allow: the mark owns its label
            let page = PageTab::Capability {
                bot: bot.map(Arc::clone),
                feature: feature.id.clone(), // rules-allow: the page tab owns the ID it names
            };
            let (owner, id) = (AgentScope::clone(scope), feature.id.clone()); // rules-allow: the 'static switch listener owns its copy of the feature ID
            let label = feature.label.as_str();
            let glyph = symbol_icon_or(feature.symbol.as_ref(), GLYPH);
            // Only a capability with settings or extensions has a page to open.
            let card = if has_details(gateway, feature) {
                self.page_card(page, label, glyph, cx)
            } else {
                Card::new(page_key(&page), label, glyph)
            };
            let switch = CardSwitch::new(
                enabled,
                cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.update_draft(
                        &owner,
                        |draft| {
                            if let Some(config) = draft.mobius_mut() {
                                config.middleware.set_enabled(id.as_str(), on);
                            }
                        },
                        cx,
                    );
                }),
            );
            let mut card = card.detail(CardDetail::Switch(switch.locked(locked)));
            if let Some(warning) = warning {
                card = card.status(CardMark::Warning, warning);
            }
            grid = grid.card(card);
        }
        Some(grid)
    }

    /// One capability's own page: its settings and extensions. Status and Save are page
    /// actions, as on a settings section.
    pub(in crate::ui) fn render_capability(
        &mut self,
        bot: Option<Arc<str>>,
        feature: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        let scope = Rc::new(bot.map_or(AgentScope::Defaults, AgentScope::Bot));
        self.ensure_draft(&scope, window, cx);
        let key = SharedString::from(format!("capability:{}:{feature}", scope.key()));
        let draft = self.bots.drafts.get(scope.as_ref());
        let gateway = self.client.state.gateway.as_ref();
        let found = draft.zip(gateway).and_then(|(draft, gateway)| {
            let features = &gateway.agent_catalog.middleware_features;
            let feature = features.iter().find(|candidate| candidate.id == feature)?;
            Some((draft, gateway, feature, draft.mobius()?))
        });
        let Some((draft, gateway, feature, config)) = found else {
            return page(key, PageHeader::new("Capability")).child(self.agent_unavailable(&scope));
        };
        let enabled = feature.required || config.middleware.enabled(&feature.id);
        let mut group = Group::new();
        for setting in settings(feature) {
            group = group.child(self.setting_row(PAGE, &scope, draft, feature, setting, cx));
        }
        for extension in extensions(gateway, feature) {
            group = group.child(Self::extension_row(&scope, config, extension, enabled, cx));
        }
        let header = PageHeader::new(feature.label.as_str()).subtitle(feature.description.as_str());
        page(key, header).child(group)
    }

    /// A select option's label; model routes read as their model and reasoning.
    pub(super) fn option_label<'a>(
        &self,
        mut options: impl Iterator<Item = (&'a str, &'a str)>,
        value: &str,
    ) -> String {
        let models = self
            .client
            .state
            .gateway
            .iter()
            .flat_map(|gateway| &gateway.agent_catalog.models);
        if let Some(choice) = models.into_iter().find(|choice| *choice.route == *value) {
            return self.choice_summary(choice);
        }
        options
            .find(|(option, _)| *option == value)
            .map_or_else(|| value.to_owned(), |(_, label)| label.to_owned())
    }
}
