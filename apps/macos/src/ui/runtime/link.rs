//! The gateway link as the interface presents it, and the connection lifecycle:
//! user connects, automatic reconnects that keep the workspace, and gateway switches.

use super::*;
use crate::gateway::ConnectionStability;
use mobius::SessionId;

/// Unified gateway connection state presented across chat, sidebar and Settings
/// (matching iOS `GatewayLifecycle.IndicatorKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::ui) enum IndicatorKind {
    Ready,
    Unstable,
    Connecting,
    Starting,
    Reconnecting,
    NoNetwork,
    Failed,
}

/// Single source of truth for connection dots, spinners, badges and popovers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct ConnectionIndicator {
    pub kind: IndicatorKind,
    pub stability: ConnectionStability,
    pub tone: Tone,
    pub label: &'static str,
    pub detail: Option<String>,
    pub is_loading: bool,
    pub shows_in_chat: bool,
    pub shows_reconnect: bool,
    pub menu_title: &'static str,
    pub menu_detail: Option<String>,
}

impl ConnectionIndicator {
    pub(in crate::ui) fn derive(
        link: &Link,
        stability: ConnectionStability,
        local_gateway: bool,
    ) -> Self {
        match link {
            Link::Ready => Self::from_ready(stability),
            Link::Connecting(_) => Self::from_connecting(stability, local_gateway),
            Link::Reconnecting { message, .. } => Self::from_reconnecting(stability, message),
            Link::Failed(message) => Self::from_failed(stability, message),
        }
    }

    fn from_ready(stability: ConnectionStability) -> Self {
        match stability {
            ConnectionStability::Stable => Self {
                kind: IndicatorKind::Ready,
                stability,
                tone: Tone::Success,
                label: "Ready",
                detail: None,
                is_loading: false,
                shows_in_chat: false,
                shows_reconnect: false,
                menu_title: "Ready",
                menu_detail: None,
            },
            ConnectionStability::Unstable => Self {
                kind: IndicatorKind::Unstable,
                stability,
                tone: Tone::Warning,
                label: "Unstable",
                detail: Some("Connection is unstable.".into()),
                is_loading: false,
                shows_in_chat: true,
                shows_reconnect: true,
                menu_title: "Ready",
                menu_detail: Some("Connection is unstable".into()),
            },
            ConnectionStability::NoNetwork => Self::offline(stability),
        }
    }

    fn from_connecting(stability: ConnectionStability, local_gateway: bool) -> Self {
        if local_gateway {
            return Self {
                kind: IndicatorKind::Starting,
                stability,
                tone: Tone::Warning,
                label: "Starting",
                detail: Some("Starting the local gateway.".into()),
                is_loading: true,
                shows_in_chat: true,
                shows_reconnect: true,
                menu_title: "Starting",
                menu_detail: Some("Starting the local gateway".into()),
            };
        }
        let unstable = stability == ConnectionStability::Unstable;
        Self {
            kind: IndicatorKind::Connecting,
            stability,
            tone: Tone::Warning,
            label: "Connecting",
            detail: unstable.then(|| "Connection is unstable.".into()),
            is_loading: true,
            shows_in_chat: unstable,
            shows_reconnect: true,
            menu_title: "Connecting",
            menu_detail: unstable.then(|| "Connection is unstable".into()),
        }
    }

    fn from_reconnecting(stability: ConnectionStability, message: &str) -> Self {
        if message == crate::gateway::GATEWAY_STARTING {
            return Self {
                kind: IndicatorKind::Starting,
                stability,
                tone: Tone::Warning,
                label: "Starting",
                detail: Some("Your gateway is waking up.".into()),
                is_loading: true,
                shows_in_chat: true,
                shows_reconnect: true,
                menu_title: "Starting",
                menu_detail: Some("Your gateway is waking up".into()),
            };
        }
        if stability == ConnectionStability::NoNetwork {
            return Self::offline(stability);
        }
        let unstable = stability == ConnectionStability::Unstable;
        Self {
            kind: IndicatorKind::Reconnecting,
            stability,
            tone: Tone::Error,
            label: "Reconnecting",
            detail: unstable.then(|| "Connection is unstable.".into()),
            is_loading: true,
            shows_in_chat: true,
            shows_reconnect: true,
            menu_title: "Reconnecting",
            menu_detail: unstable.then(|| "Connection is unstable".into()),
        }
    }

    fn from_failed(stability: ConnectionStability, message: &str) -> Self {
        let trimmed = message.trim().trim_end_matches('.');
        let detail = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        Self {
            kind: IndicatorKind::Failed,
            stability,
            tone: Tone::Error,
            label: "Not connected",
            detail: detail.as_ref().map(|d| format!("{d}.")),
            is_loading: false,
            shows_in_chat: false,
            shows_reconnect: true,
            menu_title: "Not connected",
            menu_detail: detail,
        }
    }

    fn offline(stability: ConnectionStability) -> Self {
        Self {
            kind: IndicatorKind::NoNetwork,
            stability,
            tone: Tone::Error,
            label: "Offline",
            detail: Some("No internet connection.".into()),
            is_loading: false,
            shows_in_chat: true,
            shows_reconnect: true,
            menu_title: "Offline",
            menu_detail: Some("No internet connection".into()),
        }
    }
    /// Compact status summary (`"Title · Detail"`, or `"Title"` when no detail applies).
    pub(in crate::ui) fn summary(&self) -> SharedString {
        match &self.menu_detail {
            Some(detail) => format!("{} · {detail}", self.menu_title).into(),
            None => SharedString::new_static(self.menu_title),
        }
    }

    /// Unified tone-coloured spinner or dot matching this connection state.
    pub(in crate::ui) fn mark(&self, p: &Palette) -> AnyElement {
        let color = self.tone.color(p);
        if self.is_loading {
            Spinner::new(glyph::INLINE).color(color).into_any_element()
        } else {
            status_dot(color).into_any_element()
        }
    }
}

impl Workspace {
    /// Centralized gateway connection presentation shared by chat, sidebar and Settings.
    pub(in crate::ui) fn connection_indicator(&self) -> ConnectionIndicator {
        ConnectionIndicator::derive(
            &self.client.link,
            self.client.stability,
            self.client.local_gateway,
        )
    }

    /// Reconnects the currently selected gateway (used by status popovers and menus).
    pub(in crate::ui) fn reconnect_current_gateway(&mut self, cx: &mut Context<Self>) {
        let target = Self::connection(&self.current_gateway());
        match self.client.gateway.as_ref() {
            Some(gateway) => match gateway.connect(target) {
                Ok(()) => {
                    self.client.epoch += 1;
                    self.set_link(Link::Connecting(String::new()), cx);
                    cx.notify();
                }
                Err(error) => self.report(crate::gateway::describe(&error)),
            },
            None => self.report("Gateway is unavailable"),
        }
    }

    /// The single place that changes the connection state and tells the native bridge.
    pub(in crate::ui) fn set_link(&mut self, link: Link, cx: &mut Context<Self>) {
        if !link.is_ready() {
            self.chat_ui.history = Default::default();
            self.bots.disconnect(cx);
            self.shell.recaps = Default::default();
        }
        self.native.set_connected(link.is_ready());
        self.client.set_link(link);
    }

    /// What the app calls the current gateway (`gateway_display_name`).
    pub(in crate::ui) fn gateway_name(&self) -> String {
        self.gateway_display_name(&self.current_gateway())
            .into_owned()
    }

    pub(in crate::ui) fn link_label(&self) -> String {
        match &self.client.link {
            Link::Connecting(_) if self.client.local_gateway => {
                "Starting the local gateway…".into()
            }
            Link::Connecting(label) if label.is_empty() => "Connecting…".into(),
            Link::Connecting(label) => format!("Connecting to {label}…"),
            Link::Ready if self.client.local_gateway => "Local gateway".into(),
            Link::Ready => format!("Connected to {}", self.gateway_name()),
            Link::Reconnecting { endpoint, .. } => {
                let gateway = endpoint.as_ref().map_or(GatewayRef::Local, |endpoint| {
                    GatewayRef::Saved(endpoint.clone()) // rules-allow: the link keeps its endpoint; the label needs a gateway of its own
                });
                format!("Reconnecting to {}…", self.gateway_display_name(&gateway))
            }
            Link::Failed(message) => format!("Disconnected: {message}"),
        }
    }

    /// Connects to `connection`; the gateway already open and ready is left alone.
    pub(in crate::ui) fn connect(&mut self, connection: Connection, cx: &mut Context<Self>) {
        match self.client.connect(connection) {
            Ok(false) => return,
            Ok(true) => self.set_link(Link::Connecting(String::new()), cx),
            Err(error) => self.report(error),
        }
        cx.notify();
    }

    pub(in crate::ui) fn connecting(
        &mut self,
        label: String,
        same_endpoint: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if same_endpoint {
            self.client.reopen = true;
            self.cancel_session_selection();
        } else {
            self.switch_gateway(window, cx);
        }
        self.set_link(Link::Connecting(label), cx);
    }

    /// Leaves the previous gateway's session state; pages that still mean something stay.
    fn switch_gateway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.provider_setup.reset();
        self.bots.disconnect(cx);
        self.bots = Default::default();
        self.memory = Default::default();
        self.model_picker = None;
        self.expanded.clear();
        self.stop_voice();
        self.save_draft(cx);
        self.draft_workspace = UNSELECTED_FOLDER.into();
        self.draft_bot = None;
        self.draft_auto.clear();
        self.interrupt_uploads();
        self.stop_dictation();
        self.cancel_session_selection();
        self.runtime.draft_owner = None;
        self.client.reopen = false;
        self.runtime.desktop_held = false;
        self.forget_agent_browsers(cx);
        self.forget_browsers();
        self.forget_desktops();
        for tab in self.content.tabs.values() {
            self.native.close_panel(&tab.id);
        }
        self.content.tabs.clear();
        self.content.navigation = Default::default();
        self.transcript_scrolls.clear();
        let primary = std::mem::take(&mut self.page_tabs)
            .into_iter()
            .find(|tab| !matches!(tab, PageTab::Content(_)))
            .map_or(PageTab::Draft, gateway_page);
        self.page_tabs = vec![primary];
        self.active_page = 0;
        self.history = Default::default();
        self.native.hide_panel();
        if !self.client.endpoint.is_empty() {
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.client.state = GatewayState::default();
        self.client.storage = Default::default();
        self.storage = Default::default();
        self.runtime.thumbnails.clear_files();
    }

    pub(super) fn connected(
        &mut self,
        endpoint: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shell.reload_gateways();
        let resumed = self.client.connected(&endpoint);
        self.set_link(Link::Connecting(endpoint), cx);
        if !resumed {
            self.runtime.draft_owner = None;
            self.load_draft("", window, cx);
        }
    }

    pub(super) fn reconnecting(
        &mut self,
        endpoint: Option<String>,
        attempt: u32,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if attempt == 1 && message == crate::gateway::GATEWAY_STARTING {
            self.announce(
                Tone::Info,
                "Your gateway is starting. Reconnecting automatically.".into(),
            );
        } else if attempt == 1 {
            self.report(format!("Lost the gateway connection: {message}"));
        }
        self.client.reopen = true;
        self.runtime.desktop_held = false;
        self.cancel_session_selection();
        self.set_link(
            Link::Reconnecting {
                endpoint,
                attempt,
                message,
            },
            cx,
        );
    }

    /// The connection reopens `session_id` right behind authentication; when this window
    /// holds that chat's events, it keeps them and takes only the newer ones.
    pub(super) fn resuming(&mut self, request_id: Arc<str>, session_id: SessionId) {
        self.client.resume(request_id, session_id);
    }

    /// After Ready: re-open the chat a reconnect interrupted and land sections that lost their page.
    pub(super) fn resume_after_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.client.settle() {
            let name = self.gateway_name();
            self.announce(Tone::Success, format!("Paired with {name}"));
            return;
        }
        if self
            .client
            .state
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.provider_instances.is_empty())
        {
            let message = "Connect a model provider in Providers to start chatting.";
            self.announce(Tone::Info, message.into());
        }
        // A möbius Cloud gateway is named by its plan, which the Account page otherwise reads.
        if self.cloud_plan_unknown() {
            self.cloud(crate::host::platform::CloudAction::Refresh);
        }
        self.restore_last_chat(window, cx);
        self.select_primary_page(window, cx);
    }

    /// Opens the primary page's chat unless it is open, or lands a section on its page.
    pub(super) fn select_primary_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((index, tab)) = self
            .page_tabs
            .iter()
            .enumerate()
            .find(|(_, tab)| !matches!(tab, PageTab::Content(_)))
        else {
            return;
        };
        match tab {
            PageTab::Chat(_) if !self.active_session_ready() => self.select_page(index, window, cx),
            PageTab::Empty(navigation::Section::Bots) => {
                self.select_section(navigation::Section::Bots, window, cx);
            }
            PageTab::Providers => self.open_providers(window, cx),
            PageTab::Extensions => self.open_extensions(window, cx),
            _ => {}
        }
    }
}

/// Where a page lands on another gateway: chats and documents become a draft.
fn gateway_page(page: PageTab) -> PageTab {
    use navigation::Section;
    match page {
        PageTab::Gateway(_)
        | PageTab::Settings(_)
        | PageTab::Defaults
        | PageTab::AgentDefaults(_)
        | PageTab::Capability { bot: None, .. }
        | PageTab::Empty(Section::Mobius) => page,
        PageTab::Event(_) | PageTab::Empty(Section::Events) => PageTab::Empty(Section::Events),
        PageTab::Bot(_)
        | PageTab::BotSettings(..)
        | PageTab::Capability { bot: Some(_), .. }
        | PageTab::Empty(Section::Bots) => PageTab::Empty(Section::Bots),
        PageTab::Provider(_)
        | PageTab::ProviderPart(..)
        | PageTab::ProviderDraft(_)
        | PageTab::Providers => PageTab::Providers,
        PageTab::Extension(_) | PageTab::Extensions => PageTab::Extensions,
        _ => PageTab::Draft,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicator_reports_ready_and_stability_qualifiers() {
        let ready = ConnectionIndicator::derive(&Link::Ready, ConnectionStability::Stable, false);
        assert_eq!(ready.kind, IndicatorKind::Ready);
        assert!(!ready.shows_in_chat);
        assert!(!ready.shows_reconnect);
        assert_eq!(ready.menu_title, "Ready");
        assert_eq!(ready.menu_detail, None);

        let unstable =
            ConnectionIndicator::derive(&Link::Ready, ConnectionStability::Unstable, false);
        assert_eq!(unstable.kind, IndicatorKind::Unstable);
        assert_eq!(unstable.tone, Tone::Warning);
        assert!(unstable.shows_in_chat);
        assert!(unstable.shows_reconnect);
        assert_eq!(unstable.menu_title, "Ready");
        assert_eq!(
            unstable.menu_detail.as_deref(),
            Some("Connection is unstable")
        );
    }

    #[test]
    fn indicator_reports_offline_starting_and_failed_states() {
        let offline = ConnectionIndicator::derive(
            &Link::Reconnecting {
                endpoint: None,
                attempt: 2,
                message: "network is unreachable".into(),
            },
            ConnectionStability::NoNetwork,
            false,
        );
        assert_eq!(offline.kind, IndicatorKind::NoNetwork);
        assert!(!offline.is_loading);
        assert!(offline.shows_in_chat);
        assert_eq!(offline.menu_title, "Offline");
        assert_eq!(
            offline.menu_detail.as_deref(),
            Some("No internet connection")
        );

        let starting = ConnectionIndicator::derive(
            &Link::Reconnecting {
                endpoint: None,
                attempt: 1,
                message: crate::gateway::GATEWAY_STARTING.into(),
            },
            ConnectionStability::Stable,
            false,
        );
        assert_eq!(starting.kind, IndicatorKind::Starting);
        assert!(starting.is_loading);
        assert!(starting.shows_in_chat);
        assert_eq!(
            starting.menu_detail.as_deref(),
            Some("Your gateway is waking up")
        );

        let failed = ConnectionIndicator::derive(
            &Link::Failed("Unauthorized.".into()),
            ConnectionStability::Stable,
            false,
        );
        assert_eq!(failed.kind, IndicatorKind::Failed);
        assert!(!failed.shows_in_chat);
        assert_eq!(failed.menu_detail.as_deref(), Some("Unauthorized"));
    }
}
