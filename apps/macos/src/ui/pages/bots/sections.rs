//! The agent settings page and body, and the Identity and System prompt sections.

use super::settings::AgentScope;
use crate::ui::Workspace;
use crate::ui::chat::ModelTarget;
use crate::ui::primitives::{
    BotMood, CardGrid, CardMark, EmptyState, Group, Page, PageHeader, Row, Section, StackedField,
    Type, Typography as _, face, lively_face, page, shape_picker, space, swatch_picker, text_field,
    textarea, width,
};
use crate::ui::router::{AgentSection, PageTab};
use crate::ui::theme::Accent;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, IntoElement as _, ParentElement as _, Pixels, SharedString,
    Styled as _, Window, div, px,
};
use gpui_component::input::NumberInput;
use mobius_gateway::wire::{AgentComposition, BotShape, HarnessKind, ProviderTint};
use std::rc::Rc;
use std::sync::Arc;

/// The system prompt editor's height, or its minimum when it fills the page.
const PROMPT_HEIGHT: Pixels = px(240.);

/// Picker surfaces: a settings page, and the chat side tab.
pub(super) const PAGE: &str = "agent-page";
pub(super) const TAB: &str = "agent-tab";

impl Workspace {
    /// A Bot settings or agent defaults page: one section; status and Save are page actions.
    pub(in crate::ui) fn render_agent_page(
        &mut self,
        scope: AgentScope,
        section: AgentSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_draft(&scope, window, cx);
        let subtitle = match &scope {
            AgentScope::Defaults => {
                "The prompt, model, and capabilities new möbius Bots start from.".into()
            }
            AgentScope::Bot(id) => self
                .client
                .state
                .bot(id)
                .map_or_default(|bot| format!("{} · @{}", bot.name, bot.handle)),
        };
        let header = PageHeader::new(section.label()).subtitle(subtitle);
        let fill = section == AgentSection::Prompt;
        page(
            SharedString::from(format!("agent:{}:{}", scope.key(), section.label())),
            header,
        )
        .when(fill, Page::fill)
        .child(self.agent_settings_sections(PAGE, &Rc::new(scope), &[section], window, cx))
        .into_any_element()
    }

    /// Agent defaults' landing page: one card per section, then one per capability.
    pub(in crate::ui) fn render_defaults(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scope = AgentScope::Defaults;
        self.ensure_draft(&scope, window, cx);
        let defaults = self.client.state.gateway.as_ref().and_then(|gateway| {
            let defaults = gateway.agent_catalog.bot_defaults.as_ref()?;
            Some(&defaults.config)
        });
        let header = PageHeader::new("Agent defaults")
            .subtitle("The prompt, model, and capabilities new möbius Bots start from.");
        page("agent-defaults", header)
            .child(self.agent_cards(&scope, &AgentSection::DEFAULTS, defaults, cx))
            .children(self.capabilities_grid(&scope, cx))
            .into_any_element()
    }

    /// The capability cards of `scope` under their heading, once it has a möbius draft.
    pub(super) fn capabilities_grid(
        &self,
        scope: &AgentScope,
        cx: &Context<Self>,
    ) -> Option<Section> {
        let cards = self.capability_cards(scope, cx)?;
        Some(Section::new(AgentSection::Capabilities.label()).child(cards))
    }

    /// One card per settings section of `scope` but Capabilities, whose every capability
    /// has its own card: the model's name, and a mark on unsaved edits. Each opens its section.
    pub(super) fn agent_cards(
        &self,
        scope: &AgentScope,
        sections: &[AgentSection],
        config: Option<&AgentComposition>,
        cx: &Context<Self>,
    ) -> CardGrid {
        let draft = self.bots.drafts.get(scope);
        let edits = draft.map(|draft| (draft, draft.composed(cx)));
        let mut grid = CardGrid::new();
        for &section in sections {
            if section == AgentSection::Capabilities {
                continue;
            }
            let page = match scope {
                AgentScope::Defaults => PageTab::AgentDefaults(section),
                AgentScope::Bot(id) => PageTab::BotSettings(Arc::clone(id), section),
            };
            let mut card = self.page_card(page, section.label(), section.glyph(), cx);
            if let (AgentSection::Model, Some(config)) = (section, config) {
                card = card.subtext(self.model_name(&config.provider));
            }
            if let Some((draft, composed)) = &edits
                && composed.differs_in(&draft.base, section)
            {
                card = if draft.rejected.is_some() {
                    card.status(CardMark::Failed, "Rejected")
                } else {
                    card.status(CardMark::Warning, "Unsaved changes")
                };
            }
            grid = grid.card(card);
        }
        grid
    }

    /// The agent settings as a self-contained body; its tab toolbar carries status and Save.
    pub(in crate::ui) fn agent_settings_body(
        &mut self,
        scope: AgentScope,
        sections: &[AgentSection],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_draft(&scope, window, cx);
        self.agent_settings_sections(TAB, &Rc::new(scope), sections, window, cx)
    }

    /// `surface` names where the sections show, so a picker opens only there; its pickers
    /// share `scope`.
    fn agent_settings_sections(
        &self,
        surface: &'static str,
        scope: &Rc<AgentScope>,
        sections: &[AgentSection],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.bots.drafts.contains_key(scope.as_ref()) {
            return self.agent_unavailable(scope).into_any_element();
        }
        let fill = sections == [AgentSection::Prompt];
        let mut body = div()
            .flex()
            .flex_col()
            .gap(space::L)
            .when(fill, |body| body.flex_1().min_h_0());
        for section in sections {
            let content = match section {
                AgentSection::Identity => self.identity_section(scope, window, cx),
                AgentSection::Prompt => self.prompt_section(scope, fill),
                AgentSection::Model => self.model_section(surface, scope, cx),
                AgentSection::Capabilities => self.capabilities_section(surface, scope, cx),
            };
            body = body.child(if sections.len() > 1 {
                Section::new(section.label())
                    .child(content)
                    .into_any_element()
            } else {
                content.into_any_element()
            });
        }
        body.into_any_element()
    }

    pub(super) fn agent_unavailable(&self, scope: &AgentScope) -> EmptyState {
        let detail = if !self.client.link.is_ready() {
            "Connect to a gateway first."
        } else if matches!(scope, AgentScope::Bot(_)) {
            "This Bot is no longer available."
        } else {
            "Configure a provider first."
        };
        let title = match scope {
            AgentScope::Defaults => "Agent defaults unavailable",
            AgentScope::Bot(_) => "Bot unavailable",
        };
        EmptyState::new("hi.slidersHorizontal", title).detail(detail)
    }

    fn identity_section(
        &self,
        scope: &AgentScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let section = div();
        let (Some(draft), AgentScope::Bot(id)) = (self.bots.drafts.get(scope), scope) else {
            return section;
        };
        let tint = Accent::from(draft.tint);
        let face = lively_face(
            format!("identity:{id}"),
            tint.color(),
            draft.shape,
            BotMood::Idle,
            face::FORM,
            window,
            cx,
        );
        let handle = self
            .client
            .state
            .bot(id)
            .map_or_default(|bot| format!("@{}", bot.handle));
        let harness = self.scope_harness(scope).unwrap_or(HarnessKind::Mobius);
        let mut harness_row = Row::new("identity-harness", "Harness")
            .subtitle("Chosen when the Bot was created; it can’t change.")
            .value(crate::ui::pages::harness::name(harness));
        if !self.harness_available(harness) {
            harness_row = harness_row.status(self.palette.warning, "Not available on this gateway");
        }
        // Each picker's 'static listener needs a scope of its own.
        let (color_scope, shape_scope) = (AgentScope::clone(scope), AgentScope::clone(scope));
        let group = Group::new()
            .footer(
                "Bots are AI agents. They can make mistakes. Review important answers and actions.",
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::L)
                    .px(space::L)
                    .py(space::S)
                    .child(face)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(space::XXS)
                            .child(
                                div()
                                    .typography(Type::Headline)
                                    .truncate()
                                    .child(draft.name.read(cx).value().to_string()),
                            )
                            .child(
                                div()
                                    .typography(Type::Caption)
                                    .text_color(self.palette.muted)
                                    .child(handle),
                            ),
                    ),
            )
            .child(Row::new("identity-color", "Color").control(swatch_picker(
                "identity-swatches",
                tint,
                cx.listener(move |this, accent: &Accent, _, cx| {
                    let tint = ProviderTint::from(*accent);
                    this.update_draft(&color_scope, |draft| draft.tint = tint, cx);
                }),
            )))
            .child(Row::new("identity-shape", "Shape").control(shape_picker(
                "identity-shapes",
                draft.shape,
                tint.color(),
                cx.listener(move |this, shape: &BotShape, _, cx| {
                    this.update_draft(&shape_scope, |draft| draft.shape = *shape, cx);
                }),
            )))
            .child(
                Row::new("identity-name", "Name").control(
                    div()
                        .w(width::FIELD)
                        .child(text_field(&draft.name).aria_label("Bot name")),
                ),
            )
            .child(harness_row);
        // Only a möbius Bot's description is part of its identity.
        section.child(if harness == HarnessKind::Mobius {
            group.child(
                StackedField::new("Operational description")
                    .control(textarea(&draft.description).aria_label("Operational description")),
            )
        } else {
            group
        })
    }

    /// The prompt editor; on its own page it takes the page's spare height.
    fn prompt_section(&self, scope: &AgentScope, fill: bool) -> Div {
        let section = div()
            .flex()
            .flex_col()
            .when(fill, |section| section.flex_1().min_h_0());
        let Some(draft) = self.bots.drafts.get(scope) else {
            return section;
        };
        let editor = div()
            .px(space::S)
            .py(space::XS)
            .map(|editor| {
                if fill {
                    editor.flex_1().min_h(PROMPT_HEIGHT)
                } else {
                    editor.h(PROMPT_HEIGHT)
                }
            })
            .child(
                textarea(&draft.prompt)
                    .aria_label("System prompt")
                    .appearance(false)
                    .h_full(),
            );
        section.child(Group::new().fill(fill).child(editor))
    }

    fn model_section(
        &self,
        surface: &'static str,
        scope: &Rc<AgentScope>,
        cx: &Context<Self>,
    ) -> Div {
        let section = div();
        let Some(draft) = self.bots.drafts.get(scope.as_ref()) else {
            return section;
        };
        let detail = match scope.as_ref() {
            AgentScope::Defaults => {
                "Sets the provider, model, and reasoning inherited by new Bots."
            }
            AgentScope::Bot(_) => "Sets the provider, model, and reasoning used by this Bot.",
        };
        let picker = self.model_popover(surface, ModelTarget::Draft(Rc::clone(scope)), true, cx);
        let group = Group::new().child(
            Row::new("agent-model", "Model")
                .subtitle(detail)
                .control(picker),
        );
        section.child(
            group.child(
                Row::new("agent-steps", "Maximum model steps")
                    .subtitle(
                        "Maximum primary model rounds allowed in one run before möbius stops it.",
                    )
                    .control(NumberInput::new(&draft.steps).w(width::STEPPER)),
            ),
        )
    }
}
