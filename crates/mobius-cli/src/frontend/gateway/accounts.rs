//! Focused saved-gateway settings.

use super::routing::{bot_swarm, dictation, new_chats};

use crate::frontend::terminal::masked_credential as masked;

use mobius::Result;
use mobius_gateway::client::{Endpoint, GatewayClient, GatewayEvents, GatewaySender};
use mobius_gateway::wire::{ClientCapabilities, ReadyPayload};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::frontend::terminal::{
    MAX_ENDPOINT_BYTES, Screen, TextForm, choice_row, next_input_batch,
};
use crate::frontend::terminal_text;
use crate::frontend::theme::{
    CHEVRON, PAGE_WIDTH_COMPACT, Role, STATUS_ACTIVE, brand_header, current, key_legend_indented,
};
use crate::gateway_error;
use mobius_gateway::gateway_accounts::{GatewayAccounts, environment_override_message};

const MAX_PAIRING_CODE_BYTES: usize = 512;

pub(crate) async fn run(
    terminal: &mut Screen,
    connected: &str,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
) -> Result<bool> {
    let accounts = GatewayAccounts::load().map_err(gateway_error)?;
    let mut state = State::new(accounts, connected);
    let mut dirty = true;

    loop {
        if dirty {
            draw(terminal, &state)?;
            dirty = false;
        }
        for event in next_input_batch().await {
            let event = event?;
            dirty = true;
            let action = match event {
                Event::Key(key) => state.handle_key(key),
                Event::Paste(value) => {
                    state.insert(&value);
                    Ok(Action::None)
                }
                Event::Resize(_, _) | Event::FocusGained | Event::FocusLost | Event::Mouse(_) => {
                    Ok(Action::None)
                }
            };
            match action {
                Ok(Action::None) => {}
                Ok(Action::Cancel) => return Ok(false),
                Ok(Action::Reconnect) => return Ok(true),
                Ok(Action::NewChats) => {
                    state.error = new_chats(terminal, sender, events, gateway)
                        .await
                        .err()
                        .map(|error| error.to_string());
                }
                Ok(Action::Dictation) => {
                    state.error = dictation(terminal, sender, events, gateway)
                        .await
                        .err()
                        .map(|error| error.to_string());
                }
                Ok(Action::BotSwarm) => {
                    state.error = bot_swarm(terminal, sender, events, gateway)
                        .await
                        .err()
                        .map(|error| error.to_string());
                }
                Ok(Action::Pair) => {
                    let (endpoint, code) =
                        match state.pairing_request().and_then(|(endpoint, code)| {
                            crate::authenticated_endpoint(endpoint).map(|endpoint| (endpoint, code))
                        }) {
                            Ok(request) => request,
                            Err(error) => {
                                state.error = Some(error.to_string());
                                continue;
                            }
                        };
                    if let Err(error) = state.accounts.prepare() {
                        state.error = Some(error.to_string());
                        continue;
                    }
                    state.pairing = true;
                    state.error = None;
                    draw(terminal, &state)?;
                    let paired = GatewayClient::pair(
                        &endpoint,
                        code,
                        "mobius-cli",
                        ClientCapabilities {
                            presence: true,
                            ..ClientCapabilities::default()
                        },
                    )
                    .await;
                    state.pairing = false;
                    match paired {
                        Ok((_client, paired)) => {
                            // Publish the new account state only after the durable save succeeds.
                            let mut accounts = state.accounts.clone(); // rules-allow: edits go to a copy so the shown accounts stay intact if the save fails
                            let saved = accounts
                                .add(&endpoint, paired.token)
                                .and_then(|()| accounts.save());
                            match saved {
                                Ok(()) => return Ok(true),
                                Err(error) => {
                                    state.error = Some(format!(
                                        "paired, but could not save the gateway: {error}"
                                    ));
                                }
                            }
                        }
                        Err(error) => state.error = Some(error.to_string()),
                    }
                }
                Err(error) => state.error = Some(error.to_string()),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Accounts,
    Add,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Endpoint,
    PairingCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    None,
    Cancel,
    Reconnect,
    Pair,
    NewChats,
    Dictation,
    BotSwarm,
}

struct State {
    accounts: GatewayAccounts,
    connected: String,
    page: Page,
    selection: usize,
    field: Field,
    endpoint: TextForm,
    pairing_code: TextForm,
    pairing: bool,
    override_message: Option<&'static str>,
    error: Option<String>,
}

impl State {
    fn new(accounts: GatewayAccounts, connected: &str) -> Self {
        let selection = accounts
            .endpoints()
            .position(|endpoint| endpoint == connected)
            .or_else(|| {
                accounts
                    .selected()
                    .and_then(|selected| accounts.endpoints().position(|item| item == selected))
            })
            .unwrap_or_default();
        Self {
            accounts,
            connected: connected.into(),
            page: Page::Accounts,
            selection,
            field: Field::Endpoint,
            endpoint: TextForm::new("", MAX_ENDPOINT_BYTES),
            pairing_code: TextForm::new("", MAX_PAIRING_CODE_BYTES),
            pairing: false,
            override_message: environment_override_message(),
            error: None,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> mobius_gateway::Result<Action> {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Ok(Action::None);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(Action::Cancel);
        }
        self.error = None;
        match self.page {
            Page::Accounts => self.handle_accounts_key(key),
            Page::Add => self.handle_add_key(key),
        }
    }

    fn handle_accounts_key(&mut self, key: KeyEvent) -> mobius_gateway::Result<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Ok(Action::Cancel),
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                Ok(Action::None)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                Ok(Action::None)
            }
            KeyCode::Char('i') => Ok(Action::Dictation),
            KeyCode::Char('s') => Ok(Action::BotSwarm),
            KeyCode::Char('n') => Ok(Action::NewChats),
            KeyCode::Char('a') => self.open_add(),
            KeyCode::Char('d') | KeyCode::Delete => self.forget_selected(),
            KeyCode::Enter | KeyCode::Char('r') => self.reconnect_selected(),
            KeyCode::Char(value @ '1'..='9') => {
                let selection = value as usize - '1' as usize;
                if selection < self.account_row_count() {
                    self.selection = selection;
                }
                Ok(Action::None)
            }
            _ => Ok(Action::None),
        }
    }

    fn handle_add_key(&mut self, key: KeyEvent) -> mobius_gateway::Result<Action> {
        match key.code {
            KeyCode::Esc => {
                self.page = Page::Accounts;
                self.pairing_code.value.clear();
                Ok(Action::None)
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                self.field = match self.field {
                    Field::Endpoint => Field::PairingCode,
                    Field::PairingCode => Field::Endpoint,
                };
                Ok(Action::None)
            }
            KeyCode::Backspace => {
                self.selected_input().backspace();
                Ok(Action::None)
            }
            KeyCode::Enter if self.field == Field::Endpoint => {
                self.endpoint.value.trim().parse::<Endpoint>()?;
                self.field = Field::PairingCode;
                Ok(Action::None)
            }
            KeyCode::Enter => Ok(Action::Pair),
            KeyCode::Char(value)
                if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                self.insert(value.encode_utf8(&mut [0; 4]));
                Ok(Action::None)
            }
            _ => Ok(Action::None),
        }
    }

    fn reconnect_selected(&mut self) -> mobius_gateway::Result<Action> {
        self.require_saved_management()?;
        let Some(endpoint) = self.accounts.endpoints().nth(self.selection) else {
            return self.open_add();
        };
        // Keep the current selection and credentials intact if saving the edited account list fails.
        let mut accounts = self.accounts.clone(); // rules-allow: edits go to a copy so the shown accounts stay intact if the save fails
        accounts.select(endpoint)?;
        accounts.save()?;
        self.accounts = accounts;
        Ok(Action::Reconnect)
    }

    fn forget_selected(&mut self) -> mobius_gateway::Result<Action> {
        self.require_saved_management()?;
        let Some(endpoint) = self.accounts.endpoints().nth(self.selection) else {
            return Ok(Action::None);
        };
        // Keep the current selection and credentials intact if saving the edited account list fails.
        let mut accounts = self.accounts.clone(); // rules-allow: edits go to a copy so the shown accounts stay intact if the save fails
        accounts.forget(endpoint);
        accounts.save()?;
        self.accounts = accounts;
        self.selection = self
            .selection
            .min(self.account_row_count().saturating_sub(1));
        Ok(Action::None)
    }

    fn open_add(&mut self) -> mobius_gateway::Result<Action> {
        self.require_saved_management()?;
        self.page = Page::Add;
        self.field = Field::Endpoint;
        self.endpoint.value.clear();
        self.pairing_code.value.clear();
        Ok(Action::None)
    }

    fn require_saved_management(&self) -> mobius_gateway::Result<()> {
        if let Some(message) = self.override_message {
            return Err(mobius_gateway::Error::Invalid(message.into()));
        }
        Ok(())
    }

    fn move_selection(&mut self, direction: isize) {
        let rows = self.account_row_count();
        if rows == 0 {
            return;
        }
        self.selection = crate::frontend::wrap_step(self.selection, direction, rows);
    }

    fn account_row_count(&self) -> usize {
        self.accounts.endpoints().len() + usize::from(self.override_message.is_none())
    }

    fn selected_input(&mut self) -> &mut TextForm {
        match self.field {
            Field::Endpoint => &mut self.endpoint,
            Field::PairingCode => &mut self.pairing_code,
        }
    }

    fn insert(&mut self, value: &str) {
        if self.page != Page::Add {
            return;
        }
        let input = self.selected_input();
        input.push(value);
        let error = input.error.take();
        self.error = error;
    }

    fn pairing_request(&self) -> mobius_gateway::Result<(Endpoint, String)> {
        let endpoint = self.endpoint.value.trim().parse()?;
        Ok((endpoint, self.pairing_code.value.trim().to_owned()))
    }
}

fn draw(terminal: &mut Screen, state: &State) -> Result<()> {
    terminal.draw(|frame| render(frame, state))?;
    Ok(())
}

fn render(frame: &mut ratatui::Frame<'_>, state: &State) {
    let theme = current();
    let area = crate::frontend::terminal::page_canvas(frame, PAGE_WIDTH_COMPACT);
    let page = match state.page {
        Page::Accounts => 1,
        Page::Add => 2,
    };
    let mut lines = vec![
        brand_header("gateway settings"),
        Line::styled(format!("Page {page} of 2"), theme.style(Role::Muted)),
        Line::from(""),
    ];
    let cursor_line = match state.page {
        Page::Accounts => {
            render_accounts(&mut lines, state);
            None
        }
        Page::Add => render_add(&mut lines, state),
    };
    if let Some(error) = &state.error {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!("  {}", terminal_text(error)),
            theme.style(Role::Error),
        ));
    }
    if let Some(target_line) = cursor_line {
        crate::frontend::layout::set_paragraph_line_end_cursor(frame, area, &lines, target_line, 0);
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.style(Role::Canvas))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_accounts(lines: &mut Vec<Line<'static>>, state: &State) {
    let theme = current();
    lines.push(Line::styled("  Current gateway", theme.heading()));
    lines.push(Line::from(vec![
        Span::styled(format!("  {STATUS_ACTIVE} "), theme.style(Role::Success)),
        Span::styled(terminal_text(&state.connected), theme.style(Role::Text)),
        Span::styled(" · connected", theme.style(Role::Muted)),
    ]));
    if let Some(message) = state.override_message {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!("  {}", terminal_text(message)),
            theme.style(Role::Warning),
        ));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled("  Saved gateways", theme.heading()));
    if state.accounts.endpoints().len() == 0 {
        lines.push(Line::styled(
            "  None saved · möbius uses the automatic local gateway by default.",
            theme.style(Role::Muted),
        ));
    }
    for (index, endpoint) in state.accounts.endpoints().enumerate() {
        let status = match (
            endpoint == state.connected,
            state.accounts.selected() == Some(endpoint),
        ) {
            (true, true) => "connected · selected",
            (true, false) => "connected",
            (false, true) => "selected",
            (false, false) => "saved",
        };
        choice_row(lines, index, endpoint, status, index == state.selection);
    }
    if state.override_message.is_none() {
        let index = state.accounts.endpoints().len();
        choice_row(
            lines,
            index,
            "Add gateway…",
            "Pair with an endpoint using a one-time code",
            index == state.selection,
        );
    }
    lines.push(Line::from(""));
    lines.push(if state.override_message.is_some() {
        key_legend_indented(&[
            ("n", "new chats"),
            ("i", "dictation"),
            ("s", "bot swarm"),
            ("↑↓/jk", "inspect"),
            ("esc/q", "return"),
        ])
    } else {
        key_legend_indented(&[
            ("n", "new chats"),
            ("i", "dictation"),
            ("s", "bot swarm"),
            ("enter/r", "reconnect"),
            ("a", "add"),
            ("d", "delete"),
            ("esc/q", "return"),
        ])
    });
}

fn render_add(lines: &mut Vec<Line<'static>>, state: &State) -> Option<usize> {
    let theme = current();
    lines.push(Line::styled("  Add gateway", theme.heading()));
    lines.push(Line::styled(
        "  Use tcp:// only for loopback; remote gateways require tls://.",
        theme.style(Role::Muted),
    ));
    lines.push(Line::from(""));
    let endpoint_row = field(
        lines,
        "Endpoint",
        &terminal_text(&state.endpoint.value),
        state.field == Field::Endpoint,
    );
    let code_row = field(
        lines,
        "One-time code",
        &masked(&state.pairing_code.value, 32),
        state.field == Field::PairingCode,
    );
    lines.push(Line::from(""));
    if state.pairing {
        lines.push(Line::styled("  Pairing securely…", theme.style(Role::Info)));
    } else {
        lines.push(key_legend_indented(&[
            ("tab/↑↓", "switch field"),
            ("enter", "continue/pair"),
            ("esc", "back"),
            ("ctrl-c", "return"),
        ]));
    }
    (!state.pairing).then_some(match state.field {
        Field::Endpoint => endpoint_row,
        Field::PairingCode => code_row,
    })
}

fn field(lines: &mut Vec<Line<'static>>, label: &str, value: &str, selected: bool) -> usize {
    let theme = current();
    lines.push(Line::styled(
        format!("{} {label}", if selected { CHEVRON } else { " " }),
        theme.style(if selected {
            Role::Selection
        } else {
            Role::Text
        }),
    ));
    let value_row = lines.len();
    lines.push(Line::styled(
        format!("    {value}"),
        theme.style(if selected { Role::Info } else { Role::Muted }),
    ));
    value_row
}
