mod rows;

pub(in crate::ui) use rows::{Choice, option_menu};

use super::*;
use mobius_gateway::wire::HarnessKind;

/// The harness's glyph in lists and menus; the rail draws möbius as its two-layer logo.
pub(in crate::ui) const fn glyph(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::Mobius => "bot.face",
        HarnessKind::Codex => "hi.chatGpt",
        HarnessKind::Claude => "hi.claude",
    }
}

/// The harness's name, also while no gateway describes it.
pub(in crate::ui) const fn name(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::Mobius => "möbius",
        HarnessKind::Codex => "Codex",
        HarnessKind::Claude => "Claude",
    }
}

impl Workspace {
    pub(in crate::ui) fn harness_available(&self, kind: HarnessKind) -> bool {
        self.client
            .state
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.harnesses.iter().any(|harness| harness.kind == kind))
    }

    /// Nothing is reported until a connected gateway has said what it runs.
    pub(in crate::ui) fn harness_unavailable(&self, kind: HarnessKind) -> Option<String> {
        let gateway = self.client.state.gateway.as_ref()?;
        let known = self.client.link.is_ready() && !gateway.harnesses.is_empty();
        (known && !self.harness_available(kind))
            .then(|| format!("{} isn’t available on this gateway", name(kind)))
    }
}

/// The möbius rail entry's groups, each disclosing its rows while one of its pages is open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum MobiusGroup {
    Providers,
    Extensions,
    Defaults,
}

impl MobiusGroup {
    const ALL: [Self; 3] = [Self::Providers, Self::Extensions, Self::Defaults];

    /// The group whose rows `page` belongs to.
    pub(in crate::ui) const fn of(page: &PageTab) -> Option<Self> {
        match page {
            PageTab::Providers
            | PageTab::Provider(_)
            | PageTab::ProviderPart(..)
            | PageTab::ProviderDraft(_) => Some(Self::Providers),
            PageTab::Extensions | PageTab::Extension(_) => Some(Self::Extensions),
            PageTab::Defaults
            | PageTab::AgentDefaults(_)
            | PageTab::Capability { bot: None, .. } => Some(Self::Defaults),
            _ => None,
        }
    }

    /// The group's disclosure key (`disclosed_item`).
    pub(in crate::ui) const fn key(self) -> &'static str {
        match self {
            Self::Providers => "mobius:providers",
            Self::Extensions => "mobius:extensions",
            Self::Defaults => "mobius:defaults",
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::Providers => "Providers",
            Self::Extensions => "Extensions",
            Self::Defaults => "Agent defaults",
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Providers => "hi.plugsConnected",
            Self::Extensions => "hi.squaresFour",
            Self::Defaults => "hi.slidersHorizontal",
        }
    }
}

impl Workspace {
    /// Providers, Extensions and Agent defaults; the open page's group shows its rows.
    pub(in crate::ui) fn mobius_list(&self, cx: &Context<Self>) -> AnyElement {
        let mut list = crate::ui::navigation::sidebar_list();
        for group in MobiusGroup::ALL {
            let key = group.key();
            let row = self
                .page_row(
                    key,
                    group.title(),
                    Leading::glyph(group.glyph()),
                    self.group_page(group),
                    cx,
                )
                .selected(false)
                .caret(self.disclosure_shown(key) > 0.5);
            list = list
                .child(row)
                .children(self.sidebar_disclosure(key, || match group {
                    MobiusGroup::Providers => self.provider_rows(cx),
                    MobiusGroup::Extensions => self.extension_rows(cx),
                    MobiusGroup::Defaults => self.submenu_rows(&PageTab::Defaults, cx),
                }));
        }
        list.into_any_element()
    }

    /// The möbius landing page: one card per group, each with what the gateway holds there.
    pub(in crate::ui) fn render_mobius(&self, cx: &Context<Self>) -> Page {
        let mut grid = CardGrid::new();
        for group in MobiusGroup::ALL {
            let page = self.group_page(group);
            let mut card = self.page_card(page, group.title(), group.glyph(), cx);
            if let Some(subtext) = self.group_subtext(group) {
                card = card.detail(CardDetail::Subtext(subtext.into()));
            }
            if let Some(warning) = self.group_warning(group) {
                card = card.status(CardMark::Warning, warning);
            }
            grid = grid.card(card);
        }
        let header = PageHeader::new(name(HarnessKind::Mobius))
            .subtitle("Providers, extensions and what new bots start from");
        page("mobius", header).child(grid)
    }

    /// What a group's card says: how much the gateway holds there.
    fn group_subtext(&self, group: MobiusGroup) -> Option<String> {
        let gateway = self.client.state.gateway.as_ref()?;
        let catalog = &gateway.agent_catalog;
        match group {
            MobiusGroup::Providers => Some(match gateway.provider_instances.len() {
                0 => "No providers".into(),
                count => counted(count, "setup", "setups"),
            }),
            MobiusGroup::Extensions => Some(match catalog.extensions.len() {
                0 => "None installed".into(),
                count => format!("{count} installed"),
            }),
            MobiusGroup::Defaults => {
                let defaults = catalog.bot_defaults.as_ref()?;
                Some(self.model_name(&defaults.config.provider))
            }
        }
    }

    /// What needs attention in a group, as its card's mark says it.
    fn group_warning(&self, group: MobiusGroup) -> Option<&'static str> {
        let gateway = self.client.state.gateway.as_ref()?;
        match group {
            MobiusGroup::Providers => self
                .client
                .state
                .profile
                .as_ref()?
                .provider_usage
                .iter()
                .any(|usage| usage.error.is_some())
                .then_some("A provider reports a usage error"),
            MobiusGroup::Extensions => gateway
                .agent_catalog
                .extensions
                .iter()
                .any(|extension| !extension.hooks.is_empty() && !extension.hooks_trusted)
                .then_some("Hooks disabled until trusted"),
            MobiusGroup::Defaults => None,
        }
    }

    /// Opens the provider setups, as a provider failure's action does.
    pub(in crate::ui) fn open_providers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_page(self.group_page(MobiusGroup::Providers), window, cx);
    }

    /// Opens the preferred installed extension, or the empty Extensions landing.
    pub(in crate::ui) fn open_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_page(self.group_page(MobiusGroup::Extensions), window, cx);
    }

    /// Reopen the last selection only while it is still in this gateway's catalog.
    fn group_page(&self, group: MobiusGroup) -> PageTab {
        match group {
            MobiusGroup::Providers => self
                .last_details()
                .and_then(|d| d.provider.as_deref())
                .and_then(|id| self.provider_record(id))
                .or_else(|| {
                    self.client
                        .state
                        .gateway
                        .as_ref()?
                        .provider_instances
                        .first()
                })
                .map_or(PageTab::Providers, |provider| {
                    PageTab::Provider(provider.selection.instance.clone()) // rules-allow: the page tab owns the id
                }),
            MobiusGroup::Extensions => self
                .preferred_extension_id()
                .map_or(PageTab::Extensions, PageTab::Extension),
            MobiusGroup::Defaults => PageTab::Defaults,
        }
    }
}
