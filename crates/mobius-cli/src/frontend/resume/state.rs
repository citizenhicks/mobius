use std::collections::HashMap;
use std::sync::Arc;

use mobius::backend::checkpoint::ExecutionOutcome;
use mobius::protocol::{MessageAuthor, ModelStepContentPhase};
use mobius_gateway::wire::{
    BotRecord, ReadyPayload, SessionActivityState, SessionRecord, TranscriptItemContent,
    TranscriptPage,
};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};

use crate::frontend::terminal::{
    chat_indicators, is_pristine_empty, session_needs_you, session_title, shorten_home,
    terminal_line, terminal_text,
};
use crate::frontend::theme::Role;

/// Context describing where the Resume picker was launched from.
#[derive(Debug, Default)]
pub(in crate::frontend) struct ResumeContext {
    pub(in crate::frontend) current_session_id: Option<mobius::SessionId>,
    pub(in crate::frontend) current_workspace_id: Option<String>,
    pub(in crate::frontend) current_cwd: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResumeFocus {
    Search,
    Filter,
    Status,
    Sort,
}

impl ResumeFocus {
    const fn next(self) -> Self {
        match self {
            Self::Search => Self::Filter,
            Self::Filter => Self::Status,
            Self::Status => Self::Sort,
            Self::Sort => Self::Search,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Search => Self::Sort,
            Self::Filter => Self::Search,
            Self::Status => Self::Filter,
            Self::Sort => Self::Status,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScopeFilter {
    Cwd,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusFilter {
    All,
    Pinned,
    NeedsYou,
}

impl StatusFilter {
    const fn step(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::All, true) | (Self::NeedsYou, false) => Self::Pinned,
            (Self::Pinned, true) | (Self::All, false) => Self::NeedsYou,
            (Self::NeedsYou, true) | (Self::Pinned, false) => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SortOrder {
    Updated,
    Created,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Density {
    Compact,
    Comfy,
}

impl Density {
    pub(super) const fn rows_per_item(self) -> usize {
        match self {
            Self::Compact => 1,
            Self::Comfy => 2,
        }
    }

    const fn toggle(self) -> Self {
        match self {
            Self::Compact => Self::Comfy,
            Self::Comfy => Self::Compact,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreviewRole {
    User,
    Assistant,
    Reasoning,
    Meta,
}

#[derive(Debug)]
pub(super) struct PreviewBlock {
    pub(super) role: PreviewRole,
    pub(super) text: String,
}

#[derive(Debug)]
pub(super) enum PreviewEntry {
    Loading,
    Ready(Vec<PreviewBlock>),
    Error(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResumeAction {
    None,
    Exit,
    Open(mobius::SessionId),
    SetPinned {
        session_id: mobius::SessionId,
        pinned: bool,
    },
    Delete(mobius::SessionId),
}

#[derive(Debug)]
pub(super) struct ResumeState {
    pub(super) context: ResumeContext,
    pub(super) focus: ResumeFocus,
    pub(super) scope: ScopeFilter,
    pub(super) status: StatusFilter,
    pub(super) sort: SortOrder,
    pub(super) density: Density,
    pub(super) preview_open: bool,
    pub(super) query: String,
    pub(super) selected: usize,
    pub(super) scroll: usize,
    pub(super) visible_items: usize,
    pub(super) confirm_delete: Option<mobius::SessionId>,
    pub(super) notice: Option<(String, Role)>,
    pub(super) pending_preview: Option<(Arc<str>, mobius::SessionId)>,
    pub(super) previews: HashMap<mobius::SessionId, PreviewEntry>,
    pub(super) pending_mutation: Option<Arc<str>>,
}

impl ResumeState {
    pub(super) fn new(context: ResumeContext, gateway: &ReadyPayload) -> Self {
        let mut state = Self {
            context,
            focus: ResumeFocus::Search,
            scope: ScopeFilter::Cwd,
            status: StatusFilter::All,
            sort: SortOrder::Updated,
            density: Density::Compact,
            preview_open: false,
            query: String::new(),
            selected: 0,
            scroll: 0,
            visible_items: 1,
            confirm_delete: None,
            notice: None,
            pending_preview: None,
            previews: HashMap::new(),
            pending_mutation: None,
        };
        if state.filtered_indices(gateway).is_empty() {
            state.scope = ScopeFilter::All;
        }
        state
    }

    pub(super) fn matches_cwd(&self, session: &SessionRecord) -> bool {
        if let Some(current_id) = self.context.current_workspace_id.as_deref() {
            return session.session_context.workspace_id.as_deref() == Some(current_id);
        }
        let Some(cwd) = self.context.current_cwd.as_deref() else {
            return false;
        };
        let Some(label) = session.session_context.workspace_label.as_deref() else {
            return false;
        };
        if label == cwd || shorten_home(label) == shorten_home(cwd) {
            return true;
        }
        std::path::Path::new(cwd)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| label == name)
    }

    pub(super) fn filtered_indices(&self, gateway: &ReadyPayload) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        let mut indices: Vec<usize> = gateway
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                if is_pristine_empty(session) {
                    return false;
                }
                if self.scope == ScopeFilter::Cwd && !self.matches_cwd(session) {
                    return false;
                }
                match self.status {
                    StatusFilter::Pinned if !session.pinned => return false,
                    StatusFilter::NeedsYou if !session_needs_you(session) => return false,
                    StatusFilter::All | StatusFilter::Pinned | StatusFilter::NeedsYou => {}
                }
                if query.is_empty() {
                    return true;
                }
                matches_query(session, &gateway.bots, &query)
            })
            .map(|(index, _)| index)
            .collect();
        indices.sort_by(|left, right| {
            let (Some(left), Some(right)) =
                (gateway.sessions.get(*left), gateway.sessions.get(*right))
            else {
                return std::cmp::Ordering::Equal;
            };
            let primary = match self.sort {
                SortOrder::Updated => right.updated_at.cmp(&left.updated_at),
                SortOrder::Created => right.created_at.cmp(&left.created_at),
            };
            primary
                .then_with(|| right.sequence.cmp(&left.sequence))
                .then_with(|| right.session_id.cmp(&left.session_id))
        });
        indices
    }

    pub(super) fn clamp(&mut self, total: usize) {
        if total == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        self.selected = self.selected.min(total - 1);
        let page = self.visible_items.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + page {
            self.scroll = self.selected + 1 - page;
        }
        self.scroll = self.scroll.min(total.saturating_sub(page));
    }

    pub(super) fn selected_session<'a>(
        &self,
        gateway: &'a ReadyPayload,
        filtered: &[usize],
    ) -> Option<&'a SessionRecord> {
        let index = *filtered.get(self.selected)?;
        gateway.sessions.get(index)
    }

    pub(super) fn needs_preview(&self, gateway: &ReadyPayload) -> Option<mobius::SessionId> {
        if !self.preview_open {
            return None;
        }
        let filtered = self.filtered_indices(gateway);
        let session = self.selected_session(gateway, &filtered)?;
        if self.previews.contains_key(&session.session_id) {
            return None;
        }
        if self
            .pending_preview
            .as_ref()
            .is_some_and(|(_, id)| *id == session.session_id)
        {
            return None;
        }
        Some(session.session_id.share())
    }

    pub(super) fn record_preview_page(
        &mut self,
        session_id: mobius::SessionId,
        page: &TranscriptPage,
    ) {
        let lines = summarize_preview(page);
        self.previews.insert(session_id, PreviewEntry::Ready(lines));
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, gateway: &ReadyPayload) -> ResumeAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return ResumeAction::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return ResumeAction::Exit;
        }
        if let Some(target) = self.confirm_delete.as_ref() {
            let target = target.share();
            return match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    self.confirm_delete = None;
                    ResumeAction::Delete(target)
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.confirm_delete = None;
                    self.notice = None;
                    ResumeAction::None
                }
                _ => ResumeAction::None,
            };
        }
        self.notice = None;
        let filtered = self.filtered_indices(gateway);
        let total = filtered.len();
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.handle_ctrl_key(key.code, gateway, &filtered);
        }
        match key.code {
            KeyCode::Esc => {
                if self.query.is_empty() {
                    ResumeAction::Exit
                } else {
                    self.query.clear();
                    self.reset_selection();
                    ResumeAction::None
                }
            }
            KeyCode::Tab => {
                self.focus = self.focus.next();
                ResumeAction::None
            }
            KeyCode::BackTab => {
                self.focus = self.focus.prev();
                ResumeAction::None
            }
            KeyCode::Left => {
                self.step_option(false);
                ResumeAction::None
            }
            KeyCode::Right => {
                self.step_option(true);
                ResumeAction::None
            }
            KeyCode::Up => {
                self.move_selection(-1, total);
                ResumeAction::None
            }
            KeyCode::Down => {
                self.move_selection(1, total);
                ResumeAction::None
            }
            KeyCode::PageUp => {
                let step = isize::try_from(self.visible_items.max(1)).unwrap_or(10);
                self.move_selection(-step, total);
                ResumeAction::None
            }
            KeyCode::PageDown => {
                let step = isize::try_from(self.visible_items.max(1)).unwrap_or(10);
                self.move_selection(step, total);
                ResumeAction::None
            }
            KeyCode::Home => {
                self.selected = 0;
                self.clamp(total);
                ResumeAction::None
            }
            KeyCode::End => {
                self.selected = total.saturating_sub(1);
                self.clamp(total);
                ResumeAction::None
            }
            KeyCode::Enter => self
                .selected_session(gateway, &filtered)
                .map_or(ResumeAction::None, |session| {
                    ResumeAction::Open(session.session_id.share())
                }),
            KeyCode::Delete => {
                if let Some(session) = self.selected_session(gateway, &filtered) {
                    self.confirm_delete = Some(session.session_id.share());
                }
                ResumeAction::None
            }
            KeyCode::Backspace => {
                self.focus = ResumeFocus::Search;
                self.query.pop();
                self.reset_selection();
                ResumeAction::None
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.focus = ResumeFocus::Search;
                self.query.push(character);
                self.reset_selection();
                ResumeAction::None
            }
            _ => ResumeAction::None,
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, gateway: &ReadyPayload) -> bool {
        let total = self.filtered_indices(gateway).len();
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let before = self.selected;
                self.move_selection(-3, total);
                self.selected != before
            }
            MouseEventKind::ScrollDown => {
                let before = self.selected;
                self.move_selection(3, total);
                self.selected != before
            }
            _ => false,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.focus = ResumeFocus::Search;
        for character in text.chars().filter(|character| !character.is_control()) {
            self.query.push(character);
        }
        self.reset_selection();
    }

    fn handle_ctrl_key(
        &mut self,
        code: KeyCode,
        gateway: &ReadyPayload,
        filtered: &[usize],
    ) -> ResumeAction {
        match code {
            KeyCode::Char('o') => {
                self.density = self.density.toggle();
                ResumeAction::None
            }
            KeyCode::Char('t') => {
                self.preview_open = !self.preview_open;
                ResumeAction::None
            }
            KeyCode::Char('p') => {
                let Some(session) = self.selected_session(gateway, filtered) else {
                    return ResumeAction::None;
                };
                ResumeAction::SetPinned {
                    session_id: session.session_id.share(),
                    pinned: !session.pinned,
                }
            }
            KeyCode::Char('d') => {
                if let Some(session) = self.selected_session(gateway, filtered) {
                    self.confirm_delete = Some(session.session_id.share());
                }
                ResumeAction::None
            }
            KeyCode::Char('u') => {
                self.query.clear();
                self.reset_selection();
                ResumeAction::None
            }
            _ => ResumeAction::None,
        }
    }

    fn step_option(&mut self, forward: bool) {
        match self.focus {
            ResumeFocus::Search | ResumeFocus::Filter => {
                self.scope = match self.scope {
                    ScopeFilter::Cwd => ScopeFilter::All,
                    ScopeFilter::All => ScopeFilter::Cwd,
                };
            }
            ResumeFocus::Status => {
                self.status = self.status.step(forward);
            }
            ResumeFocus::Sort => {
                self.sort = match self.sort {
                    SortOrder::Updated => SortOrder::Created,
                    SortOrder::Created => SortOrder::Updated,
                };
            }
        }
        self.reset_selection();
    }

    const fn reset_selection(&mut self) {
        self.selected = 0;
        self.scroll = 0;
    }

    fn move_selection(&mut self, delta: isize, total: usize) {
        if total == 0 {
            self.reset_selection();
            return;
        }
        let next = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected
                .saturating_add(delta.unsigned_abs())
                .min(total - 1)
        };
        self.selected = next;
        self.clamp(total);
    }
}

fn matches_query(session: &SessionRecord, bots: &[BotRecord], query: &str) -> bool {
    if session_title(session).to_lowercase().contains(query) {
        return true;
    }
    if session
        .first_user_message
        .as_deref()
        .is_some_and(|message| message.to_lowercase().contains(query))
    {
        return true;
    }
    if session
        .session_context
        .workspace_label
        .as_deref()
        .is_some_and(|label| label.to_lowercase().contains(query))
    {
        return true;
    }
    if session.session_id.to_lowercase().contains(query) {
        return true;
    }
    bots.iter()
        .find(|bot| bot.id == session.session_context.owner_id)
        .is_some_and(|bot| bot.handle.to_lowercase().contains(query))
}

pub(super) fn session_status_summary(session: &SessionRecord) -> String {
    let base = match session.activity.state {
        SessionActivityState::Running => "running",
        SessionActivityState::AwaitingApproval => "needs approval",
        SessionActivityState::Idle => match session.activity.last_outcome {
            Some(ExecutionOutcome::Completed) => "done",
            Some(ExecutionOutcome::Aborted) => "aborted",
            Some(ExecutionOutcome::Failed) => "failed",
            None if session.execution_stats.run_count == 0 => "new",
            None => "idle",
        },
    };
    format!("{base}{}", chat_indicators(&session.activity))
}

pub(super) fn bot_handle<'a>(bot_id: &str, bots: &'a [BotRecord]) -> Option<&'a str> {
    bots.iter()
        .find(|bot| *bot.id == *bot_id)
        .map(|bot| &*bot.handle)
}

fn summarize_preview(page: &TranscriptPage) -> Vec<PreviewBlock> {
    const MAX_PREVIEW_BLOCKS: usize = 24;
    const MAX_BLOCK_CHARS: usize = 4_000;
    let mut blocks = Vec::new();
    for item in &page.items {
        if blocks.len() >= MAX_PREVIEW_BLOCKS {
            break;
        }
        let pushed = match &item.content {
            TranscriptItemContent::Message { message } => {
                let role = if matches!(message.author, MessageAuthor::User) {
                    PreviewRole::User
                } else {
                    PreviewRole::Meta
                };
                Some((role, terminal_text(&message.text)))
            }
            TranscriptItemContent::Assistant { phase, text, .. } => {
                let role = match phase {
                    ModelStepContentPhase::Reasoning => PreviewRole::Reasoning,
                    ModelStepContentPhase::Commentary | ModelStepContentPhase::FinalAnswer => {
                        PreviewRole::Assistant
                    }
                };
                Some((role, terminal_text(text)))
            }
            TranscriptItemContent::Block { block, .. } => {
                let heading = if block.title.is_empty() {
                    terminal_line(&block.text)
                } else {
                    terminal_line(&block.title)
                };
                (!heading.is_empty()).then_some((PreviewRole::Meta, heading))
            }
            TranscriptItemContent::Notice { text, .. } => {
                Some((PreviewRole::Meta, terminal_text(text)))
            }
            TranscriptItemContent::ForkPoint { parent } => {
                Some((PreviewRole::Meta, format!("forked from {parent}")))
            }
        };
        if let Some((role, text)) = pushed {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let bounded: String = trimmed.chars().take(MAX_BLOCK_CHARS).collect();
                blocks.push(PreviewBlock {
                    role,
                    text: bounded,
                });
            }
        }
    }
    blocks
}
