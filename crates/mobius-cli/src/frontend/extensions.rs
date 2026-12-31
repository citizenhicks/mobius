//! Gateway-scoped extension catalog and lifecycle controls.

use crate::frontend::terminal::redraw_screen;
use std::sync::Arc;

use mobius::Result;
use mobius_gateway::client::{GatewayEvents, GatewaySender};
use mobius_gateway::wire::{
    ClientMessage, ConnectorAuthSpec, ConnectorAuthState, ConnectorOauthClientMode, ConnectorSpec,
    ExtensionHookRecord, ExtensionRecord, ReadyPayload, ServerFrame, ServerMessage,
    apply_session_changes,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, ListState, Paragraph, Wrap};

use super::layout::{self, VerticalBudget};
use super::terminal::{MAX_ENDPOINT_BYTES, Screen, append_text, next_input_batch, open_screen};
use super::terminal_text;
use super::theme::{
    PAGE_WIDTH_WIDE, Role, adaptive_panel, brand_header, current, key_legend_compact,
    selectable_list,
};
use crate::frontend::response::ScreenEvents;
use crate::gateway_error;

enum Confirmation {
    Uninstall {
        id: Arc<str>,
        name: Arc<str>,
    },
    Trust {
        id: Arc<str>,
        name: Arc<str>,
        digest: Arc<str>,
        hooks: Arc<[ExtensionHookRecord]>,
        scroll: u16,
    },
}

enum Mode {
    Browse,
    Install(String),
    AddMcp(String),
    ConnectSecret { id: Arc<str>, secret: String },
    Confirm(Confirmation),
}

struct Pending {
    request_id: Arc<str>,
    label: &'static str,
}

struct Notice {
    text: String,
    role: Role,
}

struct ExtensionsState {
    selected: usize,
    mode: Mode,
    pending: Option<Pending>,
    notice: Option<Notice>,
}

enum ScreenAction {
    None,
    Exit,
    Send {
        request_id: Arc<str>,
        message: Box<ClientMessage>,
        label: &'static str,
    },
}

impl ExtensionsState {
    fn new(gateway: &ReadyPayload) -> Self {
        Self {
            selected: 0,
            mode: Mode::Browse,
            pending: None,
            notice: gateway.agent_catalog.extensions.is_empty().then(|| Notice {
                text: "No connectors installed. Press m to add an MCP URL or i for a Git package."
                    .into(),
                role: Role::Muted,
            }),
        }
    }

    fn selected<'a>(&self, gateway: &'a ReadyPayload) -> Option<&'a ExtensionRecord> {
        gateway.agent_catalog.extensions.get(self.selected)
    }

    fn clamp_selection(&mut self, gateway: &ReadyPayload) {
        self.selected = self
            .selected
            .min(gateway.agent_catalog.extensions.len().saturating_sub(1));
    }

    fn move_selection(&mut self, gateway: &ReadyPayload, delta: isize) {
        if gateway.agent_catalog.extensions.is_empty() {
            return;
        }
        self.selected =
            super::wrap_step(self.selected, delta, gateway.agent_catalog.extensions.len());
        self.notice = None;
    }

    fn handle_key(&mut self, key: KeyEvent, gateway: &ReadyPayload) -> ScreenAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return ScreenAction::None;
        }
        if crate::frontend::terminal::exit_key(key) {
            return ScreenAction::Exit;
        }
        if self.pending.is_some() {
            return if key.code == KeyCode::Char('q') {
                ScreenAction::Exit
            } else {
                ScreenAction::None
            };
        }
        if matches!(&self.mode, Mode::Browse) {
            self.handle_browse_key(key, gateway)
        } else if let Mode::Install(source) = &mut self.mode {
            let source = std::mem::take(source);
            self.handle_install_key(key, source)
        } else if let Mode::AddMcp(url) = &mut self.mode {
            let url = std::mem::take(url);
            self.handle_add_mcp_key(key, url)
        } else if let Mode::ConnectSecret { id, secret } = &mut self.mode {
            let id = Arc::clone(id);
            let secret = std::mem::take(secret);
            self.handle_secret_key(key, id, secret)
        } else {
            self.handle_confirmation_key(key)
        }
    }

    fn handle_add_mcp_key(&mut self, key: KeyEvent, mut url: String) -> ScreenAction {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Enter => {
                let trimmed = url.trim().to_owned();
                self.mode = Mode::Browse;
                if trimmed.is_empty() {
                    return ScreenAction::None;
                }
                let name = connector_slug_from_url(&trimmed);
                let spec = ConnectorSpec {
                    name,
                    label: None,
                    description: trimmed.clone(), // rules-allow: user-entered MCP URL is both description and endpoint
                    symbol: None,
                    icon_url: None,
                    mcp_url: Some(trimmed.into()),
                    auth: ConnectorAuthSpec::Oauth2 {
                        group: None,
                        client_mode: ConnectorOauthClientMode::Dcr,
                        client_id: None,
                        authorization_url: None,
                        token_url: None,
                        scopes: Vec::new(),
                        extra_params: Default::default(),
                        setup_url: None,
                        setup_instructions: None,
                    },
                    skills: Vec::new(),
                    trigger: None,
                    webhook_provision: None,
                    recipe: None,
                };
                request_action("Add connector", |request_id| {
                    ClientMessage::InstallConnector {
                        request_id,
                        spec: Box::new(spec),
                    }
                })
            }
            KeyCode::Backspace => {
                url.pop();
                self.mode = Mode::AddMcp(url);
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                append_text(&mut url, &character.to_string(), MAX_ENDPOINT_BYTES);
                self.mode = Mode::AddMcp(url);
                self.notice = None;
                ScreenAction::None
            }
            _ => {
                self.mode = Mode::AddMcp(url);
                ScreenAction::None
            }
        }
    }

    fn handle_secret_key(
        &mut self,
        key: KeyEvent,
        id: Arc<str>,
        mut secret: String,
    ) -> ScreenAction {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Enter => {
                self.mode = Mode::Browse;
                let trimmed = secret.trim().to_owned();
                if trimmed.is_empty() {
                    return ScreenAction::None;
                }
                request_action("Connect", |request_id| ClientMessage::ConnectExtension {
                    request_id,
                    id,
                    secret: Some(trimmed),
                    client_id: None,
                    client_secret: None,
                    redirect_uri: None,
                    webhook_secret: None,
                })
            }
            KeyCode::Backspace => {
                secret.pop();
                self.mode = Mode::ConnectSecret { id, secret };
                ScreenAction::None
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                append_text(&mut secret, &character.to_string(), MAX_ENDPOINT_BYTES);
                self.mode = Mode::ConnectSecret { id, secret };
                ScreenAction::None
            }
            _ => {
                self.mode = Mode::ConnectSecret { id, secret };
                ScreenAction::None
            }
        }
    }

    fn handle_install_key(&mut self, key: KeyEvent, mut source: String) -> ScreenAction {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Enter => {
                let start = source.len() - source.trim_start().len();
                source.truncate(source.trim_end().len());
                source.drain(..start);
                self.mode = Mode::Browse;
                install_action(source)
            }
            KeyCode::Backspace => {
                source.pop();
                self.mode = Mode::Install(source);
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let rejected = append_text(&mut source, &character.to_string(), MAX_ENDPOINT_BYTES);
                self.mode = Mode::Install(source);
                if rejected {
                    self.fail(format!(
                        "Source input is limited to {MAX_ENDPOINT_BYTES} bytes."
                    ));
                } else {
                    self.notice = None;
                }
                ScreenAction::None
            }
            _ => {
                self.mode = Mode::Install(source);
                ScreenAction::None
            }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent, gateway: &ReadyPayload) -> ScreenAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ScreenAction::Exit,
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
                self.move_selection(gateway, -1);
                ScreenAction::None
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                self.move_selection(gateway, 1);
                ScreenAction::None
            }
            KeyCode::Home => {
                self.selected = 0;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::End if !gateway.agent_catalog.extensions.is_empty() => {
                self.selected = gateway.agent_catalog.extensions.len() - 1;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char('i') => {
                self.mode = Mode::Install(String::new());
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char('m') => {
                self.mode = Mode::AddMcp(String::new());
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char('c') => {
                let Some(extension) = self.selected(gateway) else {
                    self.fail("There is no connector to connect.");
                    return ScreenAction::None;
                };
                match &*extension.auth {
                    ConnectorAuthSpec::Bearer { .. } => {
                        self.mode = Mode::ConnectSecret {
                            id: Arc::clone(&extension.id),
                            secret: String::new(),
                        };
                        self.notice = None;
                        ScreenAction::None
                    }
                    ConnectorAuthSpec::Oauth2 { .. } | ConnectorAuthSpec::None => {
                        let id = Arc::clone(&extension.id);
                        request_action("Connect", |request_id| ClientMessage::ConnectExtension {
                            request_id,
                            id,
                            secret: None,
                            client_id: None,
                            client_secret: None,
                            redirect_uri: None,
                            webhook_secret: None,
                        })
                    }
                }
            }
            KeyCode::Char('d') => {
                let Some(extension) = self.selected(gateway) else {
                    self.fail("There is no connector to disconnect.");
                    return ScreenAction::None;
                };
                let id = Arc::clone(&extension.id);
                request_action("Disconnect", |request_id| {
                    ClientMessage::DisconnectExtension { request_id, id }
                })
            }
            KeyCode::Char('u') => {
                let Some(extension) = self.selected(gateway) else {
                    self.fail("There is no extension to update.");
                    return ScreenAction::None;
                };
                let id = Arc::clone(&extension.id);
                request_action("Update", |request_id| ClientMessage::UpdateExtension {
                    request_id,
                    id,
                })
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                let Some(extension) = self.selected(gateway) else {
                    self.fail("There is no extension to uninstall.");
                    return ScreenAction::None;
                };
                self.mode = Mode::Confirm(Confirmation::Uninstall {
                    id: Arc::clone(&extension.id),
                    name: Arc::clone(&extension.name),
                });
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char('t') => {
                let Some(extension) = self.selected(gateway) else {
                    self.fail("There is no extension to trust.");
                    return ScreenAction::None;
                };
                if extension.hooks.is_empty() {
                    self.fail("The selected extension has no executable hooks.");
                } else if extension.hooks_trusted {
                    let (id, expected_digest) =
                        (Arc::clone(&extension.id), Arc::clone(&extension.digest));
                    return request_action("Untrust", |request_id| {
                        ClientMessage::TrustExtensionHooks {
                            request_id,
                            id,
                            expected_digest,
                            trusted: false,
                        }
                    });
                } else {
                    // Pin the reviewed hook snapshot and digest until the user confirms this exact version.
                    self.mode = Mode::Confirm(Confirmation::Trust {
                        id: Arc::clone(&extension.id),
                        name: Arc::clone(&extension.name),
                        digest: Arc::clone(&extension.digest),
                        hooks: Arc::clone(&extension.hooks),
                        scroll: 0,
                    });
                    self.notice = None;
                }
                ScreenAction::None
            }
            _ => ScreenAction::None,
        }
    }

    fn handle_confirmation_key(&mut self, key: KeyEvent) -> ScreenAction {
        match key.code {
            KeyCode::Up => {
                if let Mode::Confirm(Confirmation::Trust { scroll, .. }) = &mut self.mode {
                    *scroll = scroll.saturating_sub(1);
                }
                ScreenAction::None
            }
            KeyCode::PageUp => {
                if let Mode::Confirm(Confirmation::Trust { scroll, .. }) = &mut self.mode {
                    *scroll = scroll.saturating_sub(5);
                }
                ScreenAction::None
            }
            KeyCode::Down => {
                if let Mode::Confirm(Confirmation::Trust { scroll, .. }) = &mut self.mode {
                    *scroll = scroll.saturating_add(1);
                }
                ScreenAction::None
            }
            KeyCode::PageDown => {
                if let Mode::Confirm(Confirmation::Trust { scroll, .. }) = &mut self.mode {
                    *scroll = scroll.saturating_add(5);
                }
                ScreenAction::None
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.notice = None;
                ScreenAction::None
            }
            KeyCode::Char('y' | 'Y') => {
                let Mode::Confirm(confirmation) = std::mem::replace(&mut self.mode, Mode::Browse)
                else {
                    unreachable!("confirmation handler requires a confirmation")
                };
                match confirmation {
                    Confirmation::Uninstall { id, .. } => {
                        request_action("Uninstall", |request_id| {
                            ClientMessage::UninstallExtension { request_id, id }
                        })
                    }
                    Confirmation::Trust { id, digest, .. } => {
                        request_action("Trust", |request_id| ClientMessage::TrustExtensionHooks {
                            request_id,
                            id,
                            expected_digest: digest,
                            trusted: true,
                        })
                    }
                }
            }
            _ => ScreenAction::None,
        }
    }

    fn paste(&mut self, text: &str) {
        let Mode::Install(source) = &mut self.mode else {
            return;
        };
        if append_text(source, text.trim(), MAX_ENDPOINT_BYTES) {
            self.fail(format!(
                "Source input is limited to {MAX_ENDPOINT_BYTES} bytes."
            ));
        } else {
            self.notice = None;
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.notice = Some(Notice {
            text: message.into(),
            role: Role::Error,
        });
    }

    fn begin(&mut self, request_id: Arc<str>, label: &'static str) {
        self.pending = Some(Pending { request_id, label });
        self.notice = None;
    }

    fn complete(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.notice = Some(Notice {
                text: format!("{} complete.", pending.label),
                role: Role::Success,
            });
        }
    }
}

/// Runs the extension manager in its own terminal screen.
/// # Errors
///
/// Returns terminal, transport, or gateway failures.
pub async fn standalone(
    sender: GatewaySender,
    mut events: GatewayEvents,
    mut gateway: ReadyPayload,
) -> Result<()> {
    let (_guard, mut terminal) = open_screen()?;
    run(&mut terminal, &sender, &mut events, &mut gateway).await
}

pub(in crate::frontend) async fn run(
    terminal: &mut Screen,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
) -> Result<()> {
    redraw_screen(terminal)?;
    let mut state = ExtensionsState::new(gateway);
    let mut events = ScreenEvents::new(events);
    let mut dirty = true;

    'screen: loop {
        if dirty {
            terminal.draw(|frame| render(frame, &state, gateway))?;
            dirty = false;
        }
        tokio::select! {
            frame = events.next() => {
                if let Some(frame) = frame? {
                    let ServerFrame { wire, message } = frame;
                    match message {
                        ServerMessage::Ready { payload } => {
                            gateway.update(payload);
                            state.clamp_selection(gateway);
                        }
                        ServerMessage::ConnectorAuthStarted {
                            request_id,
                            auth_url,
                            ..
                        } if state.pending.as_ref().is_some_and(|pending| {
                            pending.request_id == request_id
                        }) => {
                            state.pending = None;
                            state.notice = Some(Notice {
                                text: format!("Open in browser to complete sign-in: {auth_url}"),
                                role: Role::Info,
                            });
                        }
                        ServerMessage::GatewayConfigured { request_id, payload }
                            if state.pending.as_ref().is_some_and(|pending| {
                                pending.request_id == request_id
                            }) =>
                        {
                            gateway.update(payload);
                            state.clamp_selection(gateway);
                            state.complete();
                        }
                        ServerMessage::Rejected { request_id, message, .. }
                            if state.pending.as_ref().is_some_and(|pending| {
                                *pending.request_id == *request_id
                            }) =>
                        {
                            state.pending = None;
                            state.fail(&*message);
                        }
                        ServerMessage::Sessions { sessions, .. } => gateway.sessions = sessions,
                        ServerMessage::SessionsChanged { sessions, .. } => {
                            apply_session_changes(&mut gateway.sessions, sessions);
                        }
                        message => events.frames
                            .defer(ServerFrame { wire, message })
                            .map_err(gateway_error)?,
                    }
                } else {
                    state.pending = None;
                    state.fail("Gateway disconnected. Press q to close.");
                }
                dirty = true;
            }
            batch = next_input_batch() => {
                for event in batch {
                    let event = event?;
                    dirty = true;
                    let action = match event {
                        Event::Key(key) => state.handle_key(key, gateway),
                        Event::Paste(text) => {
                            state.paste(&text);
                            ScreenAction::None
                        }
                        Event::Resize(_, _)
                        | Event::FocusGained
                        | Event::FocusLost
                        | Event::Mouse(_) => ScreenAction::None,
                    };
                    match action {
                        ScreenAction::None => {}
                        ScreenAction::Exit => break 'screen Ok(()),
                        ScreenAction::Send { request_id, message, label } => {
                            match sender.send(*message).await {
                                Ok(()) => state.begin(request_id, label),
                                Err(error) => state.fail(error.to_string()),
                            }
                        }
                    }
                }
            }
        }
    }
}

fn install_action(source: String) -> ScreenAction {
    request_action("Install", |request_id| ClientMessage::InstallExtension {
        request_id,
        source,
        reference: None,
        subdirectory: None,
    })
}

fn request_action(
    label: &'static str,
    make_message: impl FnOnce(Arc<str>) -> ClientMessage,
) -> ScreenAction {
    let request_id = crate::fresh_id();
    ScreenAction::Send {
        message: Box::new(make_message(Arc::clone(&request_id))),
        request_id,
        label,
    }
}

fn render(frame: &mut ratatui::Frame<'_>, state: &ExtensionsState, gateway: &ReadyPayload) {
    const HEADER: usize = 0;
    const BODY: usize = 1;
    const PROMPT: usize = 2;
    const FOOTER: usize = 3;

    let theme = current();
    let area = crate::frontend::terminal::page_canvas(frame, PAGE_WIDTH_WIDE);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let header_lines = vec![
        brand_header("connectors"),
        Line::styled(
            format!("  {}", terminal_text(&gateway.machine_name)),
            theme.style(Role::Muted),
        ),
    ];
    let prompt_content = prompt_content(state);
    let prompt_len = prompt_content.as_ref().map_or(0, |(text, _)| {
        let count = Paragraph::new(text.as_str())
            .wrap(Wrap { trim: false })
            .line_count(area.width.max(1));
        u16::try_from(count).unwrap_or(u16::MAX)
    });
    let header_len = layout::line_count(&header_lines);
    let browsing = matches!(state.mode, Mode::Browse);
    let footer_len = u16::from(browsing);

    let mut budget = VerticalBudget::<4>::new(area.height);
    if !browsing {
        budget.grant(PROMPT, prompt_len);
    }
    budget.grant(BODY, 1);
    budget.grant(HEADER, header_len.min(1));
    if browsing {
        budget.grant(PROMPT, prompt_len);
    }
    budget.grant(FOOTER, footer_len);
    budget.grant(BODY, layout::panel_min_height().saturating_sub(1));
    budget.grant(HEADER, header_len.saturating_sub(1));
    budget.fill(BODY);
    let [header, body, prompt, footer] = budget.split(area);

    if !header.is_empty() {
        frame.render_widget(Paragraph::new(header_lines), header);
    }
    if !body.is_empty() {
        let [catalog, details] =
            Layout::vertical([Constraint::Percentage(35), Constraint::Min(0)]).areas(body);
        let frame_block = Block::bordered();
        let split_fits =
            frame_block.inner(catalog).height >= 1 && frame_block.inner(details).height >= 1;
        if split_fits {
            render_catalog(frame, catalog, state, gateway);
            render_details(frame, details, state, gateway);
        } else {
            render_catalog(frame, body, state, gateway);
        }
    }
    if !prompt.is_empty()
        && let Some((text, role)) = prompt_content
    {
        if let Mode::Install(source) = &state.mode {
            let clean_source = terminal_text(source);
            let source_line = format!("source: {clean_source}");
            let wrapped = layout::wrap_input(&source_line, source_line.len(), prompt.width);
            let prefix_rows = layout::wrapped_line_count(
                &[Line::raw(
                    "Install from a PQ-capable HTTPS Git URL or GitHub tree URL",
                )],
                prompt.width,
            );
            layout::set_line_cursor(
                frame,
                prompt,
                prefix_rows.saturating_add(wrapped.cursor_row),
                wrapped.cursor_col,
            );
        }
        frame.render_widget(
            Paragraph::new(text)
                .style(theme.style(role))
                .wrap(Wrap { trim: false }),
            prompt,
        );
    }
    if !footer.is_empty() && browsing {
        frame.render_widget(
            Paragraph::new(key_legend_compact(&[
                ("↑↓", "select"),
                ("m", "mcp"),
                ("i", "git"),
                ("c", "connect"),
                ("d", "disconnect"),
                ("u", "refresh"),
                ("x", "remove"),
                ("t", "hooks"),
                ("q", "close"),
            ])),
            footer,
        );
    }
}

fn render_catalog(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &ExtensionsState,
    gateway: &ReadyPayload,
) {
    let theme = current();
    let block = adaptive_panel(
        format!("Installed ({})", gateway.agent_catalog.extensions.len()),
        matches!(state.mode, Mode::Browse),
        area,
    );
    if gateway.agent_catalog.extensions.is_empty() {
        frame.render_widget(
            Paragraph::new(" No extensions installed")
                .style(theme.style(Role::Muted))
                .block(block),
            area,
        );
        return;
    }
    let rows = gateway.agent_catalog.extensions.iter().map(|extension| {
        let version = extension
            .version
            .as_deref()
            .map_or(String::new(), |version| format!(" · {version}"));
        let status = match extension.auth_state {
            ConnectorAuthState::Connected => format!("connected · {} tools", extension.tools.len()),
            ConnectorAuthState::Disconnected => "needs sign-in".into(),
            ConnectorAuthState::NotRequired => {
                if !extension.tools.is_empty() {
                    format!("{} tools", extension.tools.len())
                } else if extension.hooks.is_empty() {
                    "no hooks".into()
                } else if extension.hooks_trusted {
                    "hooks trusted".into()
                } else {
                    "hooks untrusted".into()
                }
            }
        };
        let display_name = extension.label.as_deref().unwrap_or(&extension.name);
        Line::from(vec![
            Span::styled(terminal_text(display_name), theme.heading()),
            Span::styled(
                format!(
                    " · {}{} · {status}",
                    extension.kind.as_str(),
                    terminal_text(&version)
                ),
                theme.style(Role::Muted),
            ),
        ])
    });
    let mut list_state = ListState::default().with_selected(Some(state.selected));
    frame.render_stateful_widget(selectable_list(rows).block(block), area, &mut list_state);
}

fn render_details(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &ExtensionsState,
    gateway: &ReadyPayload,
) {
    let theme = current();
    let block = Block::bordered().border_style(theme.style(Role::Border));
    let (lines, scroll) = match &state.mode {
        Mode::Confirm(Confirmation::Trust {
            name,
            digest,
            hooks,
            scroll,
            ..
        }) => (trust_review(name, digest, hooks), *scroll),
        _ => (
            state.selected(gateway).map_or_else(
                || vec![Line::styled("Nothing selected", theme.style(Role::Muted))],
                extension_details,
            ),
            0,
        ),
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(block),
        area,
    );
}

fn extension_details(extension: &ExtensionRecord) -> Vec<Line<'static>> {
    let theme = current();
    let display_name = extension.label.as_deref().unwrap_or(&extension.name);
    let mut lines = vec![
        Line::styled(
            terminal_text(display_name),
            theme.style(Role::AccentStrong).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            terminal_text(&extension.description),
            theme.style(Role::Text),
        ),
        Line::styled(
            format!("source: {}", terminal_text(&extension.source)),
            theme.style(Role::Muted),
        ),
    ];
    if !extension.tools.is_empty() {
        lines.push(Line::styled(
            format!("tools: {} discovered", extension.tools.len()),
            theme.style(Role::Success),
        ));
    }
    if extension.webhook_connected {
        lines.push(Line::styled(
            "webhook: connected",
            theme.style(Role::Success),
        ));
    }
    if let Some(reference) = &extension.reference {
        lines.push(Line::styled(
            format!("reference: {}", terminal_text(reference)),
            theme.style(Role::Muted),
        ));
    }
    if let Some(subdirectory) = &extension.subdirectory {
        lines.push(Line::styled(
            format!("path: {}", terminal_text(subdirectory)),
            theme.style(Role::Muted),
        ));
    }
    if !extension.resolved_revision.is_empty() || !extension.digest.is_empty() {
        lines.push(Line::styled(
            format!(
                "revision: {} · digest: {}",
                terminal_text(&extension.resolved_revision),
                terminal_text(&extension.digest)
            ),
            theme.style(Role::Muted),
        ));
    }
    if !extension.skills.is_empty()
        || extension.kind != mobius_gateway::wire::ExtensionKind::Connector
    {
        lines.push(Line::styled(
            if extension.skills.is_empty() {
                "skills: none".into()
            } else {
                format!("skills: {}", terminal_text(&extension.skills.join(", ")))
            },
            theme.style(Role::Info),
        ));
    }
    if !extension.hooks.is_empty() {
        lines.push(Line::styled(
            if extension.hooks_trusted {
                "hooks: trusted for this digest"
            } else {
                "hooks: untrusted — review every command before pressing t"
            },
            theme.style(if extension.hooks_trusted {
                Role::Success
            } else {
                Role::Warning
            }),
        ));
        lines.extend(extension.hooks.iter().map(hook_line));
    } else if extension.kind != mobius_gateway::wire::ExtensionKind::Connector {
        lines.push(Line::styled("hooks: none", theme.style(Role::Muted)));
    }
    lines
}

fn trust_review(name: &str, digest: &str, hooks: &[ExtensionHookRecord]) -> Vec<Line<'static>> {
    let theme = current();
    let mut lines = vec![
        Line::styled(
            format!("Trust executable hooks from {}?", terminal_text(name)),
            theme.style(Role::Warning).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            format!("digest: {}", terminal_text(digest)),
            theme.style(Role::Muted),
        ),
    ];
    lines.extend(hooks.iter().map(hook_line));
    lines
}

fn hook_line(hook: &ExtensionHookRecord) -> Line<'static> {
    let matcher = hook.matcher.as_deref().map_or(String::new(), |matcher| {
        format!(" [{}]", manifest_text(matcher))
    });
    Line::styled(
        format!(
            "{}{} · {} · {}s",
            manifest_text(&hook.event),
            matcher,
            manifest_text(&hook.command),
            hook.timeout_seconds
        ),
        current().style(Role::Code),
    )
}

fn connector_slug_from_url(raw: &str) -> String {
    let host = raw
        .split_once("://")
        .map_or(raw, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or("mcp")
        .split(':')
        .next()
        .unwrap_or("mcp")
        .trim_start_matches("mcp.")
        .trim_start_matches("api.");
    let label = host.split('.').next().unwrap_or("mcp");
    let mut slug = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "mcp".to_owned()
    } else {
        slug.chars().take(48).collect()
    }
}

fn manifest_text(value: &str) -> String {
    terminal_text(&value.escape_debug().to_string())
}

fn prompt_content(state: &ExtensionsState) -> Option<(String, Role)> {
    if let Some(pending) = &state.pending {
        return Some((format!("◉ {} in progress…", pending.label), Role::Info));
    }
    match &state.mode {
        Mode::Install(source) => Some((
            format!(
                "Install from a PQ-capable HTTPS Git URL or GitHub tree URL\nsource: {} · Enter install · Esc cancel",
                terminal_text(source)
            ),
            Role::Text,
        )),
        Mode::AddMcp(url) => Some((
            format!(
                "Add a remote HTTPS Streamable HTTP MCP Connector\nurl: {} · Enter add · Esc cancel",
                terminal_text(url)
            ),
            Role::Text,
        )),
        Mode::ConnectSecret { secret, .. } => Some((
            format!(
                "Enter API token / secret\ntoken: {} · Enter save · Esc cancel",
                "*".repeat(secret.chars().count().min(32))
            ),
            Role::Text,
        )),
        Mode::Confirm(Confirmation::Uninstall { name, .. }) => Some((
            format!(
                "Uninstall {}?\nWorkspace .mobius/extensions data is retained. y/N",
                terminal_text(name)
            ),
            Role::Warning,
        )),
        Mode::Confirm(Confirmation::Trust { name, .. }) => Some((
            format!(
                "Trust the hooks shown above for {}? y/N\n↑↓/PgUp/PgDn review all commands",
                terminal_text(name)
            ),
            Role::Warning,
        )),
        Mode::Browse => state
            .notice
            .as_ref()
            .map(|notice| (terminal_text(&notice.text), notice.role)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::fixtures::extension;

    fn gateway(extensions: Vec<ExtensionRecord>) -> ReadyPayload {
        let mut gateway = crate::frontend::fixtures::ready(Vec::new());
        gateway.agent_catalog.extensions = extensions;
        gateway
    }

    #[test]
    fn lifecycle_requests_bind_identity_and_hook_trust_to_the_digest() {
        let mut gateway = gateway(vec![extension("capability-a")]);
        let mut state = ExtensionsState::new(&gateway);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let update = state.handle_key(key(KeyCode::Char('u')), &gateway);
        state.handle_key(key(KeyCode::Char('x')), &gateway);
        let uninstall = state.handle_key(key(KeyCode::Char('y')), &gateway);
        state.handle_key(key(KeyCode::Char('t')), &gateway);
        let trust = state.handle_key(key(KeyCode::Char('y')), &gateway);
        gateway.agent_catalog.extensions[0].hooks_trusted = true;
        let untrust = state.handle_key(key(KeyCode::Char('t')), &gateway);
        let record = &gateway.agent_catalog.extensions[0];
        let actions = [update, uninstall, trust, untrust];

        let messages = actions.map(|action| {
            let ScreenAction::Send { message, .. } = action else {
                panic!("lifecycle wire operation")
            };
            message
        });
        assert!(matches!(
            messages[0].as_ref(),
            ClientMessage::UpdateExtension { id, .. } if id == &record.id
        ));
        assert!(matches!(
            messages[1].as_ref(),
            ClientMessage::UninstallExtension { id, .. } if id == &record.id
        ));
        assert!(matches!(
            messages[2].as_ref(),
            ClientMessage::TrustExtensionHooks { id, expected_digest, trusted: true, .. }
                if id == &record.id && expected_digest == &record.digest
        ));
        assert!(matches!(
            messages[3].as_ref(),
            ClientMessage::TrustExtensionHooks { id, expected_digest, trusted: false, .. }
                if id == &record.id && expected_digest == &record.digest
        ));
    }

    #[test]
    fn trust_review_shows_every_executable_command() {
        let mut record = extension("capability-a");
        let mut hooks = record.hooks.to_vec();
        hooks.push(ExtensionHookRecord {
            event: "Stop".into(),
            matcher: None,
            command: "first\nsecond\targument".into(),
            timeout_seconds: 5,
        });
        record.hooks = hooks.into();
        let text = trust_review(&record.name, &record.digest, &record.hooks)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains(&*record.digest));
        assert!(text.contains("pre_tool [shell] · review-hook --safe · 10s"));
        assert!(text.contains(r"first\nsecond\targument"));
    }
}
