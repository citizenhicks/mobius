//! The Model section: the composer's model and reasoning picker for a Bot or Bot
//! defaults, reused for its voice.

use crate::ui::Workspace;
use crate::ui::chat::{ModelTarget, configured_model};
use crate::ui::primitives::{icon, select_button};
use gpui::{Anchor, AnyElement, Context, SharedString};
use gpui_component::Disableable as _;
use mobius::protocol::ModelChoice;
use mobius_gateway::wire::ProviderConfig;
use std::borrow::Cow;

impl Workspace {
    /// The model's name alone, without its reasoning or a provider path, as a card says it.
    pub(in crate::ui) fn model_name(&self, provider: &ProviderConfig) -> String {
        let gateway = self.client.state.gateway.as_ref();
        let name = gateway
            .and_then(|gateway| configured_model(gateway, provider))
            .map_or(Cow::Borrowed(provider.model.as_str()), |choice| {
                Cow::Owned(self.model_identity(choice).0)
            });
        name.rsplit('/').next().unwrap_or_default().to_owned()
    }

    /// "GPT-6 · High", or just "GPT-6" when the route has no variant.
    pub(super) fn choice_summary(&self, choice: &ModelChoice) -> String {
        let model = self.model_identity(choice).0;
        match self.variant_label(choice) {
            Some(variant) => format!("{model} · {variant}"),
            None => model,
        }
    }

    /// The model of `target` as a select button that opens the composer's picker on
    /// `surface`; the choice goes into the draft, which Save sends.
    pub(in crate::ui::pages) fn model_popover(
        &self,
        surface: &'static str,
        target: ModelTarget,
        enabled: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (label, glyph) = self.target_current(&target).map_or_else(
            || {
                let label = self.target_unset_label(&target);
                let label = label.unwrap_or_else(|| "Select model".to_owned());
                (label, icon("hi.aiScan", &self.palette))
            },
            |choice| {
                let (_, glyph) = self.model_identity(choice);
                (self.choice_summary(choice), glyph)
            },
        );
        let id = SharedString::from(format!("model-trigger:{target:?}"));
        let trigger = select_button(id, label, Some(glyph), cx)
            .disabled(!enabled || !self.client.link.is_ready());
        self.model_picker_popover(surface, target, trigger, Anchor::TopRight, cx)
    }
}
