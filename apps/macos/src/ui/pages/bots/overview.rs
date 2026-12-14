//! A Bot's overview: its face, settings, automations and capabilities, then its chats and runs.

use super::menu::more_menu;
use super::routines::{LOADING_CAPABILITIES, LOADING_SETTINGS};
use super::settings::AgentScope;
use crate::ui::Workspace;
use crate::ui::navigation::Section as Rail;
use crate::ui::primitives::{
    BotMood, CardGrid, EmptyState, Group, Leading, Page, PageHeader, Row, Section, ago, button,
    face, lively_face, page, single_line, text_tooltip, toolbar_button,
};
use crate::ui::router::{AgentSection, PageTab};
use crate::ui::runtime::Link;
use crate::ui::theme::Accent;
use gpui::prelude::*;
use gpui::{AnyElement, Context, Role, SharedString, Window, div};
use gpui_component::Disableable as _;
use gpui_component::button::ButtonVariants as _;
use mobius_gateway::wire::{BotRecord, SessionActivityState};
use std::sync::Arc;

const CHATS_PAGE: usize = 5;

impl Workspace {
    /// The Bots landing: the preferred Bot, or the empty state.
    pub(in crate::ui) fn render_bots(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        let first = self.preferred_bot_id();
        if let Some(id) = first {
            return self.render_bot(&id, window, cx);
        }
        if self.catalog_loading() {
            return Self::loading_bot();
        }
        let create = button("create-first-bot", "New bot")
            .primary()
            .disabled(!self.client.link.is_ready())
            .on_click(cx.listener(|this, _, window, cx| this.create_bot_dialog(window, cx)));
        page("bots", PageHeader::new("Bots")).child(
            EmptyState::new("bot.face", "No bots yet")
                .detail("Durable agents and their routines.")
                .action(create),
        )
    }

    pub(in crate::ui) fn render_bot(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        // The capability cards' switches edit the Bot's draft.
        let scope = AgentScope::Bot(id.into());
        self.ensure_draft(&scope, window, cx);
        let Some(bot) = self.client.state.bot(id) else {
            if self.catalog_loading() {
                return Self::loading_bot();
            }
            return page("bot", PageHeader::new("Bot unavailable")).child(
                EmptyState::new("bot.face", "Bot unavailable")
                    .detail("This bot is no longer available."),
            );
        };
        let header = self.bot_header(bot, window, cx);
        let mut configuration = self.configuration_sections(bot, &scope, cx);
        let settings = configuration.next();
        page(SharedString::from(format!("bot:{id}")), header)
            .children(settings)
            .child(self.automations_section(bot, cx))
            .children(configuration)
            .child(self.history_section(bot, cx))
    }

    /// Whether the gateway has yet to say which Bots it has.
    fn catalog_loading(&self) -> bool {
        self.client.state.gateway.is_none() && !matches!(self.client.link, Link::Failed(_))
    }

    /// A Bot's page before its Bot arrives: placeholder cards in the final layout.
    fn loading_bot() -> Page {
        let section =
            |title: &'static str, cards| Section::new(title).child(CardGrid::new().loading(cards));
        page("bot-loading", PageHeader::new("Bots"))
            .child(section("Settings", LOADING_SETTINGS))
            .child(section("Automations", LOADING_SETTINGS / 2))
            .child(section(
                AgentSection::Capabilities.label(),
                LOADING_CAPABILITIES,
            ))
    }

    /// Thinking while one of its chats runs, watching while one waits for approval.
    pub(in crate::ui) fn bot_mood(&self, id: &str) -> BotMood {
        let states = || {
            self.client
                .state
                .sessions
                .iter()
                .filter(move |session| *session.session_context.owner_id == *id)
                .map(|session| session.activity.state)
        };
        if !self.client.link.is_ready() {
            BotMood::Sleepy
        } else if states().any(|state| state == SessionActivityState::AwaitingApproval) {
            BotMood::Watching
        } else if states().any(|state| state == SessionActivityState::Running) {
            BotMood::Thinking
        } else {
            BotMood::Idle
        }
    }

    fn bot_header(
        &self,
        bot: &BotRecord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PageHeader {
        let tint = Accent::from(bot.tint).color();
        let face = lively_face(
            format!("bot-overview:{}", bot.id),
            tint,
            bot.shape,
            self.bot_mood(&bot.id),
            face::SIDEBAR,
            window,
            cx,
        );
        let subtitle = match self.harness_unavailable(bot.harness) {
            Some(reason) => format!("@{} · {reason}", bot.handle),
            None => format!("@{}", bot.handle),
        };
        // The face is the way into the Bot's own conversation.
        let chat = bot.conversation_session_id.share();
        let label = SharedString::from(format!("Chat with {}", bot.name));
        let face = div()
            .id("bot-header-chat")
            .cursor_pointer()
            .role(Role::Button)
            .aria_label(SharedString::clone(&label))
            .tooltip(text_tooltip(label))
            .child(face)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_page(PageTab::Chat(chat.share()), window, cx);
            }));
        PageHeader::new(Arc::clone(&bot.name))
            .leading(face)
            .subtitle(subtitle)
    }

    /// The Bot the Bots landing shows, falling back to the first by name.
    pub(in crate::ui) fn preferred_bot_id(&self) -> Option<Arc<str>> {
        if let Some(bot) = self
            .last_details()
            .and_then(|d| d.bot.as_deref())
            .and_then(|id| self.client.state.bot(id))
        {
            return Some(Arc::clone(&bot.id));
        }
        self.client.state.gateway.as_ref().and_then(|gateway| {
            gateway
                .bots
                .iter()
                .min_by_key(|bot| bot.name.to_lowercase())
                .map(|bot| Arc::clone(&bot.id))
        })
    }

    /// The draft's status and Save, then New automation, More (Rename…, Delete Bot…), Edit
    /// and New chat.
    pub(in crate::ui) fn bot_page_actions(&self, id: &str, cx: &Context<Self>) -> Vec<AnyElement> {
        let Some(bot) = self.client.state.bot(id) else {
            return Vec::new();
        };
        // This release offers run actions only for the möbius harness.
        let ready = self.client.link.is_ready() && self.harness_available(bot.harness);
        let (chat, edit) = (Arc::clone(&bot.id), Arc::clone(&bot.id));
        let more = more_menu(
            toolbar_button("bot-more", "More", "hi.dotsThree", cx),
            self.bot_manage_actions(bot),
            cx,
        );
        let add = toolbar_button("bot-new-automation", "New automation", "hi.plus", cx);
        let mut actions = self.agent_status_actions(&AgentScope::Bot(Arc::clone(&bot.id)), cx);
        actions.extend([
            // A disabled button would still open its menu.
            if ready {
                more_menu(add, Self::new_automation_actions(bot), cx)
            } else {
                add.disabled(true).into_any_element()
            },
            more,
            toolbar_button("bot-edit", "Edit bot", "hi.slidersHorizontal", cx)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let page = PageTab::BotSettings(Arc::clone(&edit), AgentSection::Identity);
                    this.open_page(page, window, cx);
                }))
                .into_any_element(),
            toolbar_button("bot-new-chat", "New chat", "hi.notePencil", cx)
                .disabled(!ready)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.new_chat_for(Arc::clone(&chat), window, cx);
                }))
                .into_any_element(),
        ]);
        actions
    }

    /// What the Bot has done, under one heading: its conversations, then its automations' runs.
    fn history_section(&self, bot: &BotRecord, cx: &Context<Self>) -> Section {
        let groups = [self.chats_group(bot, cx), self.runs_group(&bot.id, cx)];
        let mut groups = groups.into_iter().flatten().peekable();
        let section = Section::new("History");
        if groups.peek().is_none() {
            return section.child(Group::new().child(Row::empty("no-history", "No history yet.")));
        }
        section.children(groups)
    }

    /// The Bot's chats, most recent first; each row opens its chat.
    fn chats_group(&self, bot: &BotRecord, cx: &Context<Self>) -> Option<Group> {
        let mut chats: Vec<_> = self
            .client
            .state
            .sessions
            .iter()
            .filter(|session| session.session_context.owner_id == bot.id)
            .collect();
        chats.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        let key = format!("chats:{}", bot.id);
        let shown = self.shown(&key, CHATS_PAGE);
        if chats.is_empty() {
            return None;
        }
        let mut group = Group::new();
        for session in chats.iter().take(shown) {
            let id = session.session_id.share();
            let title = single_line(&crate::ui::navigation::session_title(session));
            group = group.child(
                Row::new(SharedString::from(format!("bot-chat:{id}")), title)
                    .truncate()
                    .leading(Leading::Glyph("hi.note01".into()))
                    .value(ago(session.updated_at))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_page(PageTab::Chat(id.share()), window, cx);
                    })),
            );
        }
        if chats.len() > shown {
            group = group.child(Self::show_more(key, CHATS_PAGE, cx));
        }
        Some(group)
    }

    pub(in crate::ui) fn bot_settings_page(
        &mut self,
        id: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        let scope = AgentScope::Bot(Arc::clone(id));
        self.ensure_draft(&scope, window, cx);
        let body = page("chat-bot-settings", PageHeader::new("Bot settings"));
        match self.client.state.bot(id) {
            Some(bot) => body.children(self.configuration_sections(bot, &scope, cx)),
            None => body.child(self.agent_unavailable(&scope)),
        }
    }

    fn configuration_sections(
        &self,
        bot: &BotRecord,
        scope: &AgentScope,
        cx: &Context<Self>,
    ) -> impl Iterator<Item = Section> {
        let configuration = Section::new("Settings").child(self.agent_cards(
            scope,
            AgentSection::for_harness(bot.harness),
            bot.config.config.mobius().map(Arc::as_ref),
            cx,
        ));
        std::iter::once(configuration).chain(self.capabilities_grid(scope, cx))
    }

    /// Where Bot pages go when their Bot disappears.
    pub(in crate::ui) fn open_bots_landing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_page(PageTab::Empty(Rail::Bots), window, cx);
    }
}

impl Workspace {
    pub(in crate::ui) fn open_bot_page(
        &mut self,
        id: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_page(PageTab::Bot(id), window, cx);
    }
}
