//! Minimal state-driven möbius terminal frontend.

mod attention;
mod background_commands;
mod cards;
mod clipboard;
mod diff;
mod dither;
mod editor_pane;
mod events;
mod frames;
mod highlight;
mod input;
mod links;
pub(in crate::frontend) mod markdown;
pub(super) mod motion;
mod reader;
mod references;
pub(super) mod runtime;
mod tasks_centre;
mod view;

use std::sync::Arc;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::text::Line;
use tempfile::TempPath;

use self::events::UsageStatus;
use super::catalog::{KeyedWidgets, MenuItem, UiAction, UiCatalog};
use super::dashboard::CapabilityOverlay;
use super::terminal::{
    MAX_ENTRY_BYTES, bounded_terminal_text, terminal_text, truncate_bytes, truncate_display_text,
};
#[cfg(test)]
use mobius::protocol::EventMsg;
use mobius::protocol::{
    ActiveMessageDelivery, ExecApprovalRequestEvent, FrontendBlock, FrontendBlockFormat,
    FrontendBlockRole, FrontendBlockState, FrontendBlockUpdate, FrontendPickerOption, FrontendSlot,
    FrontendTone, FrontendWidget, ModelInfo, Op, RenderedBlock, SessionFileReference,
    SessionResumeRequestedEvent,
};
use mobius_gateway::wire::BlockDelta;

const MAX_COMPOSER_HISTORY_ENTRIES: usize = 100;
const MAX_TOOL_DETAIL_BYTES: usize = 512;
const MAX_TOOL_DETAIL_LINES: usize = 3;
const MAX_TITLE_BYTES: usize = 160;
const MAX_TRANSCRIPT_ENTRIES: usize = 512;
const BACKGROUND_COMMAND_LABEL: &str = "Background command";
/// Hold transient live-output tail widgets briefly so fast tool commands never flash and jump.
const LIVE_TAIL_REVEAL_DELAY: Duration = Duration::from_millis(350);

fn attachment_label(file: &SessionFileReference) -> String {
    format!("[file] {} · {} bytes", file.name, file.size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptTone {
    Assistant,
    Reasoning,
    User,
    BackgroundCommand,
    Neutral,
    Success,
    Warning,
    Error,
}

impl From<FrontendTone> for TranscriptTone {
    fn from(value: FrontendTone) -> Self {
        match value {
            FrontendTone::Neutral => Self::Neutral,
            FrontendTone::Success => Self::Success,
            FrontendTone::Warning => Self::Warning,
            FrontendTone::Error => Self::Error,
        }
    }
}

struct TranscriptEntry {
    serial: u64,
    id: Option<BlockKey>,
    group: Option<BlockKey>,
    title: Option<String>,
    role: Option<FrontendBlockRole>,
    symbol: Option<mobius::protocol::FrontendSymbol>,
    detail: Option<String>,
    text: String,
    format: FrontendBlockFormat,
    tone: TranscriptTone,
    pending: bool,
    final_answer: bool,
    recorded_at_ms: Option<i64>,
    inline_timestamp: bool,
    rendered: Option<(u16, RenderedTranscript)>,
    /// Incremental Markdown state while gateway text deltas extend this entry.
    stream: Option<Box<markdown::StreamCache>>,
}

struct RenderedTranscript {
    lines: Vec<Line<'static>>,
    wrapped_heights: Vec<usize>,
    /// The sum of `wrapped_heights`: the rows this entry fills.
    height: usize,
    /// Byte length of `TranscriptEntry::text` when this cache was last updated.
    source_bytes: usize,
    /// A running tool whose first line leads with a marker the frame replaces with a spinner.
    spinner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockKey {
    capability: Arc<str>,
    value: String,
}

/// Which end of the transcript gives way when it is over [`MAX_TRANSCRIPT_ENTRIES`].
#[derive(Clone, Copy)]
enum Evict {
    /// Keeps the newest entries, as live output and a fresh open do.
    Oldest,
    /// Keeps the oldest entries, so older history the user asked for stays shown.
    Newest,
}

/// A gateway block item still shown: the entry it draws into, and its block as the gateway
/// holds it, which each append updates before the entry is drawn again.
struct BlockItem {
    key: BlockKey,
    block: FrontendBlock,
}

struct PickerOption {
    label: String,
    description: String,
    detail: String,
    shows_detail: bool,
    action: UiAction,
    secondary: Option<UiAction>,
}

impl From<FrontendPickerOption> for PickerOption {
    fn from(option: FrontendPickerOption) -> Self {
        Self {
            label: option.label,
            description: option.description,
            detail: option.detail,
            shows_detail: false,
            action: UiAction::submit(option.op),
            secondary: None,
        }
    }
}

struct PickerState {
    title: String,
    options: Vec<PickerOption>,
    selected: usize,
    query: String,
    /// Indices of the options matching `query`, recomputed only when the query changes.
    matches: Vec<usize>,
}

impl PickerState {
    fn new(title: String, options: Vec<PickerOption>, selected: usize) -> Self {
        let matches = (0..options.len()).collect();
        Self {
            title,
            options,
            selected,
            query: String::new(),
            matches,
        }
    }

    /// Replaces the filter text and selects the first match.
    fn edit_query(&mut self, edit: impl FnOnce(&mut String)) {
        edit(&mut self.query);
        self.selected = 0;
        let query = self.query.to_lowercase();
        self.matches = self
            .options
            .iter()
            .enumerate()
            .filter(|(_, option)| {
                query.is_empty()
                    || option.label.to_lowercase().contains(&query)
                    || option.description.to_lowercase().contains(&query)
                    || option.detail.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect();
    }

    fn matching_options(&self) -> impl Iterator<Item = &PickerOption> {
        self.matches
            .iter()
            .filter_map(|index| self.options.get(*index))
    }

    const fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }

    fn selected_option(&self) -> Option<&PickerOption> {
        self.options.get(self.selected_index()?)
    }
}

struct Viewport {
    scroll: usize,
    view_height: usize,
    content_height: usize,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            scroll: usize::MAX,
            view_height: 0,
            content_height: 0,
        }
    }
}

impl Viewport {
    fn scroll_up(&mut self, rows: usize) {
        if self.max_scroll() > 0 {
            self.scroll = self.effective_scroll().saturating_sub(rows);
        }
    }

    fn scroll_down(&mut self, rows: usize) {
        let max_scroll = self.max_scroll();
        let next = self.effective_scroll().saturating_add(rows);
        self.scroll = if next >= max_scroll { usize::MAX } else { next };
    }

    fn page_height(&self) -> usize {
        self.view_height.max(1)
    }

    fn effective_scroll(&self) -> usize {
        self.scroll.min(self.max_scroll())
    }

    const fn max_scroll(&self) -> usize {
        self.content_height.saturating_sub(self.view_height)
    }

    fn update(&mut self, content_height: usize, view_height: usize) {
        self.content_height = content_height;
        self.view_height = view_height;
        if self.max_scroll() == 0 {
            self.scroll = usize::MAX;
        } else if self.scroll != usize::MAX {
            self.scroll = self.scroll.min(self.max_scroll());
        }
    }

    const fn top(&mut self) {
        self.scroll = 0;
    }

    const fn bottom(&mut self) {
        self.scroll = usize::MAX;
    }
}

struct PreviewState {
    title: String,
    subtitle: String,
    content: PreviewContent,
    viewport: Viewport,
}

impl PreviewState {
    fn background_commands() -> Self {
        let mut viewport = Viewport::default();
        viewport.top();
        Self {
            title: "Background commands".into(),
            subtitle: String::new(),
            content: PreviewContent::BackgroundCommands,
            viewport,
        }
    }

    fn help(commands: Vec<crate::frontend::catalog::MenuItem>) -> Self {
        let mut viewport = Viewport::default();
        viewport.top();
        Self {
            title: "Help & commands".into(),
            subtitle: String::new(),
            content: PreviewContent::Help(commands),
            viewport,
        }
    }

    fn diff(title: &str, text: &str) -> Self {
        Self {
            title: bounded_title(title),
            subtitle: String::new(),
            content: PreviewContent::Diff(Box::new(diff::DiffBrowser::new(text))),
            viewport: Viewport::default(),
        }
    }

    fn snapshot(
        id: Arc<str>,
        title: &str,
        subtitle: &str,
        page_id: Arc<str>,
        transcript: VecDeque<TranscriptEntry>,
        next: Option<Op>,
    ) -> Self {
        Self {
            title: bounded_title(title),
            subtitle: bounded_title(subtitle),
            content: PreviewContent::Snapshot(Box::new(SnapshotPreview::new(
                id, page_id, transcript, next,
            ))),
            viewport: Viewport::default(),
        }
    }
}

enum PreviewContent {
    BackgroundCommands,
    Help(Vec<crate::frontend::catalog::MenuItem>),
    Diff(Box<diff::DiffBrowser>),
    Snapshot(Box<SnapshotPreview>),
}

struct PendingFileDownload {
    request_id: Arc<str>,
    session_id: mobius::SessionId,
    file: SessionFileReference,
    directory: PathBuf,
    output: tokio::fs::File,
    /// The hidden file that receives the chunks; dropping it removes an unfinished download.
    staged: TempPath,
    preview: Vec<u8>,
    preview_truncated: bool,
}

struct PendingRemoteFileOpen {
    request_id: Arc<str>,
    session_id: mobius::SessionId,
    target: links::RemoteFileTarget,
    bytes: Vec<u8>,
}

struct PendingRemoteFileSave {
    request_id: Arc<str>,
    display_path: String,
    local_path: PathBuf,
    temp_dir: tempfile::TempDir,
}

struct SnapshotPreview {
    id: Arc<str>,
    page_ids: BTreeSet<Arc<str>>,
    transcript: VecDeque<TranscriptEntry>,
    next: Option<Op>,
}

impl SnapshotPreview {
    fn new(
        id: Arc<str>,
        page_id: Arc<str>,
        transcript: VecDeque<TranscriptEntry>,
        next: Option<Op>,
    ) -> Self {
        Self {
            id,
            page_ids: BTreeSet::from([page_id]),
            transcript,
            next,
        }
    }

    fn prepend(
        &mut self,
        page_id: Arc<str>,
        mut transcript: VecDeque<TranscriptEntry>,
        next: Option<Op>,
    ) {
        if !self.page_ids.insert(page_id) {
            return;
        }
        transcript.append(&mut self.transcript);
        self.transcript = transcript;
        self.next = next;
    }
}

/// The composer's editable content, also kept as a draft while the composer holds something else.
#[derive(Default, Clone)]
struct InputDraft {
    text: String,
    cursor: usize,
    pastes: BTreeMap<char, String>,
    attachments: Vec<SessionFileReference>,
}

struct LiveTailReveal {
    capability: Arc<str>,
    id: Arc<str>,
    at: Instant,
}

fn is_transient_tail(item: &FrontendWidget) -> bool {
    item.slot == FrontendSlot::TranscriptTail && item.action.is_none()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastTurnOutcome {
    Done,
    Interrupted,
}

#[derive(Default)]
struct TuiState {
    reader: reader::Reader,
    clipboard_copy: Option<clipboard::CopyResult>,
    widgets: KeyedWidgets,
    /// Earliest reveal instant for transient live-output `TranscriptTail` widgets.
    tail_visible_at: Vec<LiveTailReveal>,
    transcript: VecDeque<TranscriptEntry>,
    transcript_viewport: Viewport,
    reasoning_title: Option<String>,
    git_diff: [Option<String>; 2],
    git_diff_requests: BTreeMap<Arc<str>, usize>,
    git_diff_refresh: bool,
    composer: InputDraft,
    input_limit_reached: bool,
    upload_in_progress: bool,
    composer_history: VecDeque<String>,
    composer_history_index: Option<usize>,
    composer_history_draft: Option<InputDraft>,
    pending_message_drafts: BTreeMap<Arc<str>, InputDraft>,
    failed_message_drafts: VecDeque<InputDraft>,
    approvals: VecDeque<ExecApprovalRequestEvent>,
    approval_draft: Option<InputDraft>,
    /// The highlighted choice on the front approval card.
    approval_selection: usize,
    /// When the next reconnect probe runs while the gateway is unreachable.
    reconnect_at: Option<Instant>,
    /// A question answer whose text the composer is collecting.
    question_answer: Option<Op>,
    active_turns: Vec<Arc<str>>,
    active_message_delivery: Option<ActiveMessageDelivery>,
    turn_started_at: Option<Instant>,
    turn_outcome: Option<LastTurnOutcome>,
    usage: UsageStatus,
    context_limit: Option<i64>,
    cwd: String,
    tab_title: String,
    user_turn_ids: BTreeSet<Arc<str>>,
    first_user_message: Option<String>,
    optimistic_first_message: Option<String>,
    pending_ai_title: Option<String>,
    auto_rename_request_id: Option<Arc<str>>,
    title_prewarmed: bool,
    title_naming_attempted: bool,
    pending_title_trigger: bool,
    model: ModelInfo,
    model_route: Arc<str>,
    agent_summary: String,
    disconnected: bool,
    slash_selection: usize,
    slash_menu_dismissed: bool,
    reference_selection: usize,
    reference_menu_dismissed: bool,
    reference_cache: Option<(char, String, Vec<MenuItem>)>,
    picker: Option<PickerState>,
    preview: Option<PreviewState>,
    preview_request_id: Option<Arc<str>>,
    capability_overlay: Option<CapabilityOverlay>,
    tasks_centre: tasks_centre::TasksCentreState,
    editor: Option<editor_pane::EditorPane>,
    requested_resume: Option<SessionResumeRequestedEvent>,
    background_approval_count: usize,
    history_cursor: Option<mobius_gateway::wire::HistoryCursor>,
    history_request_id: Option<Arc<str>>,
    deletion_request_id: Option<Arc<str>>,
    file_download: Option<PendingFileDownload>,
    remote_file_open: Option<PendingRemoteFileOpen>,
    remote_file_save: Option<PendingRemoteFileSave>,
    /// Each block item still shown, for the gateway's block appends.
    block_items: HashMap<Arc<str>, BlockItem>,
}

impl TuiState {
    fn new(
        catalog: &UiCatalog,
        cwd: Option<std::path::PathBuf>,
        mut model: ModelInfo,
        model_route: Arc<str>,
        agent_summary: String,
    ) -> Self {
        model.model = terminal_text(&model.model).into();
        model.reasoning_effort = model
            .reasoning_effort
            .map(|effort| terminal_text(&effort).into());
        Self {
            widgets: catalog.initial_widgets(),
            active_message_delivery: Some(ActiveMessageDelivery::Steer),
            cwd: cwd.map_or_else(
                || "Bot conversation".into(),
                |cwd| terminal_text(&cwd.display().to_string()),
            ),
            tab_title: "New chat".into(),
            model,
            model_route,
            agent_summary,
            ..Self::default()
        }
    }

    fn is_working(&self) -> bool {
        self.active_turn().is_some() && self.approval().is_none() && !self.disconnected
    }

    fn editor_focused(&self) -> bool {
        self.editor.as_ref().is_some_and(|pane| pane.focused)
    }

    /// Whether the empty-chat welcome moon header is currently visible.
    fn shows_welcome(&self) -> bool {
        self.transcript.is_empty()
            && self.approval().is_none()
            && self.inline_question().is_none()
            && self
                .visible_transcript_tails(Instant::now())
                .next()
                .is_none()
            && self.picker.is_none()
            && self.preview.is_none()
            && self.capability_overlay.is_none()
    }

    fn note_live_tail(&mut self, capability: &Arc<str>, item: &FrontendWidget, now: Instant) {
        if !is_transient_tail(item)
            || self
                .tail_visible_at
                .iter()
                .any(|entry| entry.capability == *capability && entry.id == item.id)
        {
            return;
        }
        self.tail_visible_at.push(LiveTailReveal {
            capability: Arc::clone(capability),
            id: Arc::clone(&item.id),
            at: now + LIVE_TAIL_REVEAL_DELAY,
        });
    }

    fn prune_live_tails(&mut self) {
        self.tail_visible_at.retain(|entry| {
            self.widgets.iter().any(|(owner, item)| {
                *owner == entry.capability && item.id == entry.id && is_transient_tail(item)
            })
        });
    }

    fn visible_transcript_tails(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = &(Arc<str>, Arc<FrontendWidget>)> {
        self.widgets.iter().filter(move |(capability, item)| {
            item.slot == FrontendSlot::TranscriptTail
                && self.is_transcript_tail_visible(capability, &item.id, now)
        })
    }

    fn is_transcript_tail_visible(&self, capability: &str, id: &str, now: Instant) -> bool {
        self.tail_visible_at
            .iter()
            .find(|entry| &*entry.capability == capability && &*entry.id == id)
            .is_none_or(|entry| now >= entry.at)
    }

    fn next_tail_reveal(&self, now: Instant) -> Option<Instant> {
        self.tail_visible_at
            .iter()
            .filter_map(|entry| (entry.at > now).then_some(entry.at))
            .min()
    }

    /// Whether any animated indicator is on screen: a working turn, reconnect, running task
    /// in Tasks Centre, or the welcome moon.
    fn is_animating(&self) -> bool {
        motion::enabled()
            && (self.is_working()
                || self.reconnect_at.is_some()
                || self.shows_welcome()
                || (self.tasks_centre.open && self.tasks_centre.has_running()))
    }

    /// Puts composer text carried over from a previous connection back in place.
    fn restore_unsent(&mut self, draft: Option<String>) {
        if let Some(draft) = draft {
            self.composer.cursor = draft.len();
            self.composer.text = draft;
        }
    }

    fn message_delivery(&self) -> ActiveMessageDelivery {
        self.active_message_delivery
            .unwrap_or(ActiveMessageDelivery::Steer)
    }

    fn alternate_message_delivery(&self) -> ActiveMessageDelivery {
        match self.message_delivery() {
            ActiveMessageDelivery::Steer => ActiveMessageDelivery::Queue,
            ActiveMessageDelivery::Queue => ActiveMessageDelivery::Steer,
        }
    }

    fn active_turn(&self) -> Option<&Arc<str>> {
        self.approval()
            .map(|request| &request.turn_id)
            .or_else(|| self.active_turns.first())
    }

    fn composer_target_turn(&self) -> Option<&str> {
        self.active_message_delivery
            .and_then(|_| self.active_turn())
            .map(|turn_id| &**turn_id)
    }

    fn start_turn(&mut self, turn_id: Arc<str>) {
        if !self.active_turns.contains(&turn_id) {
            self.active_turns.push(turn_id);
        }
        self.turn_started_at.get_or_insert_with(Instant::now);
        self.turn_outcome = None;
    }

    fn clear_turn_outcome(&mut self) -> bool {
        self.turn_outcome.take().is_some()
    }

    fn tab_title(&self) -> &str {
        if self.tab_title.is_empty() {
            "New chat"
        } else {
            &self.tab_title
        }
    }

    fn user_turn_count(&self) -> usize {
        self.user_turn_ids.len()
    }

    fn note_submitted_first_message(&mut self, text: &str) {
        if self.first_user_message.is_none()
            && self.optimistic_first_message.is_none()
            && !text.trim().is_empty()
        {
            self.optimistic_first_message = Some(text.to_owned());
        }
    }

    /// The open chat's final answer text so far, for Apple Intelligence titles to reflect what
    /// the chat became (matching macOS `Workspace::first_reply`).
    fn first_reply(&self) -> String {
        self.transcript
            .iter()
            .filter(|entry| entry.final_answer && !entry.text.trim().is_empty())
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn tab_status(&self) -> crate::frontend::terminal_status::TabStatus<'_> {
        use crate::frontend::terminal_status::{AttentionKind, TabStatus};
        if let Some(request) = self.approval() {
            let message = request
                .calls
                .first()
                .and_then(|call| call.preview.as_ref())
                .map(|preview| preview.title.as_str())
                .filter(|title| !title.is_empty())
                .unwrap_or(request.reason.as_str());
            return TabStatus::Attention {
                kind: AttentionKind::Permission,
                message,
            };
        }
        if let Some(question) = self.inline_question() {
            return TabStatus::Attention {
                kind: AttentionKind::Question,
                message: &question.text,
            };
        }
        if self.disconnected {
            return TabStatus::Interrupted;
        }
        if self.is_working() {
            return TabStatus::Working;
        }
        match self.turn_outcome {
            Some(LastTurnOutcome::Interrupted) => TabStatus::Interrupted,
            Some(LastTurnOutcome::Done) => TabStatus::Done,
            None => TabStatus::Idle,
        }
    }

    fn approval(&self) -> Option<&ExecApprovalRequestEvent> {
        self.approvals.front()
    }

    /// The first open decision a capability asks of the reader, shown inline under the chat.
    fn inline_question(&self) -> Option<&mobius::protocol::FrontendActionListItem> {
        self.widgets
            .iter()
            .find_map(|(_, widget)| widget.pending_attention_items().next())
    }

    fn begin_approval(&mut self, request: ExecApprovalRequestEvent) {
        self.start_turn(Arc::clone(&request.turn_id));
        if self
            .approvals
            .iter()
            .any(|pending| pending.id == request.id)
        {
            return;
        }
        if self.approvals.is_empty() {
            self.approval_draft = Some(self.take_input_draft());
            self.approval_selection = 0;
        }
        self.approvals.push_back(request);
        self.sync_attention_approvals();
    }

    fn remove_approval(&mut self, id: &str) {
        if self.approval().is_some_and(|approval| &*approval.id == id) {
            self.take_approval();
        } else {
            self.approvals.retain(|approval| &*approval.id != id);
            self.sync_attention_approvals();
        }
    }

    fn take_approval(&mut self) -> Option<Arc<str>> {
        let request = self.approvals.pop_front()?;
        self.approval_selection = 0;
        self.sync_attention_approvals();
        self.composer.text.clear();
        self.composer.pastes.clear();
        self.composer.cursor = 0;
        self.input_limit_reached = false;
        self.slash_menu_dismissed = false;
        self.reference_menu_dismissed = false;
        self.restore_draft();
        Some(request.id)
    }

    fn restore_draft(&mut self) {
        if self.approvals.is_empty()
            && let Some(draft) = self.approval_draft.take()
        {
            self.restore_input_draft(draft);
        }
    }

    fn take_input_draft(&mut self) -> InputDraft {
        std::mem::take(&mut self.composer)
    }

    fn snapshot_input_draft(&self) -> InputDraft {
        self.composer.clone() // rules-allow: the snapshot restores the composer after a failed send
    }

    fn restore_failed_message(&mut self, draft: InputDraft) {
        if self.stash_message_draft(draft) {
            self.push(
                "message not sent · Ctrl-R to recover it",
                TranscriptTone::Warning,
            );
        }
    }

    fn recover_unconfirmed_messages(&mut self) {
        let pending = std::mem::take(&mut self.pending_message_drafts);
        if pending.is_empty() {
            return;
        }
        let mut queued = false;
        for (_, draft) in pending {
            queued |= self.stash_message_draft(draft);
        }
        self.push(
            if queued {
                "message delivery unconfirmed · check chat before resending · Ctrl-R recovers saved drafts"
            } else {
                "message delivery unconfirmed · check chat before resending"
            },
            TranscriptTone::Warning,
        );
    }

    fn stash_message_draft(&mut self, draft: InputDraft) -> bool {
        if self.composer.text.is_empty()
            && self.composer.attachments.is_empty()
            && self.approval().is_none()
        {
            self.replace_input_draft(draft);
            false
        } else {
            self.failed_message_drafts.push_back(draft);
            true
        }
    }

    fn restore_input_draft(&mut self, mut draft: InputDraft) {
        for attachment in std::mem::take(&mut self.composer.attachments) {
            if !draft
                .attachments
                .iter()
                .any(|existing| existing.id == attachment.id)
            {
                draft.attachments.push(attachment);
            }
        }
        self.set_composer(draft);
    }

    fn replace_input_draft(&mut self, draft: InputDraft) {
        self.set_composer(draft);
        self.input_limit_reached = false;
        self.slash_menu_dismissed = false;
        self.reference_menu_dismissed = false;
    }

    fn set_composer(&mut self, mut draft: InputDraft) {
        draft.cursor = draft.cursor.min(draft.text.len());
        self.composer = draft;
    }

    fn remember_composer_input(&mut self, input: String) {
        if input.is_empty() {
            return;
        }
        if self.composer_history.len() >= MAX_COMPOSER_HISTORY_ENTRIES {
            self.composer_history.pop_front();
        }
        self.composer_history.push_back(input);
        self.composer_history_index = None;
        self.composer_history_draft = None;
    }

    fn composer_history_up(&mut self) {
        if self.composer_history.is_empty() {
            return;
        }
        let index = if let Some(index) = self.composer_history_index {
            index.saturating_sub(1)
        } else {
            let draft = self.take_input_draft();
            self.composer.attachments.clone_from(&draft.attachments);
            self.composer_history_draft = Some(draft);
            self.composer_history.len() - 1
        };
        self.recall_composer_input(index);
    }

    fn recover_saved_message(&mut self) {
        let Some(saved) = self.failed_message_drafts.pop_front() else {
            return;
        };
        if !self.composer.text.is_empty() || !self.composer.attachments.is_empty() {
            let current = self.take_input_draft();
            self.failed_message_drafts.push_back(current);
        }
        self.replace_input_draft(saved);
        self.composer_history_index = None;
        self.composer_history_draft = None;
    }

    fn composer_history_down(&mut self) {
        let Some(index) = self.composer_history_index else {
            return;
        };
        if index + 1 < self.composer_history.len() {
            self.recall_composer_input(index + 1);
        } else {
            self.composer_history_index = None;
            if let Some(draft) = self.composer_history_draft.take() {
                self.restore_input_draft(draft);
            }
        }
    }

    fn recall_composer_input(&mut self, index: usize) {
        let Some(entry) = self.composer_history.get_mut(index) else {
            return;
        };
        let input = std::mem::take(entry);
        self.composer.text.clear();
        self.composer.pastes.clear();
        self.composer.cursor = 0;
        self.insert_paste(&input);
        if let Some(entry) = self.composer_history.get_mut(index) {
            *entry = input;
        }
        self.composer_history_index = Some(index);
    }

    fn apply_block(&mut self, rendered: RenderedBlock) {
        let capability = Arc::<str>::from(rendered.capability);
        let mut block = rendered.block;
        let title = bounded_title(&std::mem::take(&mut block.title));
        let mut text = bounded_terminal_text(&super::block_text(&block), MAX_ENTRY_BYTES);
        let detail = (block.state == FrontendBlockState::Pending
            && matches!(
                block.role,
                FrontendBlockRole::Tool | FrontendBlockRole::WebSearch
            )
            && !text.is_empty())
        .then(|| std::mem::take(&mut text));
        let id = block.id.map(|value| BlockKey {
            capability: Arc::clone(&capability),
            value,
        });
        let group = block.group.map(|value| BlockKey { capability, value });
        if let Some(id) = id.as_ref()
            && let Some(entry) = self
                .transcript
                .iter_mut()
                .rev()
                .find(|entry| entry.id.as_ref() == Some(id))
        {
            if block.update == FrontendBlockUpdate::Append {
                block.update.apply(&mut entry.text, &text);
                truncate_display_text(&mut entry.text, MAX_ENTRY_BYTES);
                if detail.is_some() {
                    entry.detail = detail;
                }
            } else {
                entry.text = text;
                entry.detail = detail;
            }
            if !title.is_empty() {
                entry.title = Some(title);
            }
            entry.role = Some(block.role);
            entry.format = block.format;
            entry.tone = block.tone.into();
            if group.is_some() {
                entry.group = group;
            }
            entry.pending = block.state == FrontendBlockState::Pending;
            entry.rendered = None;
            entry.stream = None;
            return;
        }
        // A failed turn's abort notice repeats the error right above it; the gateway's
        // transcript drops it the same way.
        if block.role == FrontendBlockRole::Notice
            && block.tone != FrontendTone::Error
            && !text.is_empty()
            && self
                .transcript
                .iter()
                .rev()
                .find(|entry| entry.role.is_some())
                .is_some_and(|last| {
                    last.role == Some(FrontendBlockRole::Notice)
                        && matches!(last.tone, TranscriptTone::Error)
                        && last.text == text
                })
        {
            return;
        }
        self.transcript.push_back(TranscriptEntry {
            serial: reader::next_serial(),
            id,
            group,
            title: (!title.is_empty()).then_some(title),
            role: Some(block.role),
            symbol: block.symbol,
            detail,
            text,
            format: block.format,
            tone: block.tone.into(),
            pending: block.state == FrontendBlockState::Pending,
            final_answer: false,
            recorded_at_ms: None,
            inline_timestamp: false,
            rendered: None,
            stream: None,
        });
        self.trim_transcript(Evict::Oldest);
    }

    /// Remembers which entry the gateway's block item `item` draws into, and its block.
    fn remember_block(&mut self, item: Arc<str>, capability: &str, block: &FrontendBlock) {
        if let Some(value) = &block.id {
            let key = BlockKey {
                capability: capability.into(),
                value: value.clone(), // rules-allow: the entry key and the block each own the block id
            };
            let block = block.clone(); // rules-allow: the entry draws from the block while this copy takes appends
            self.block_items.insert(item, BlockItem { key, block });
        }
    }

    /// Applies a gateway block append to its item's block and draws the entry again from the
    /// whole block, as reopening the chat draws it.
    fn apply_block_delta(&mut self, item: &str, delta: BlockDelta) {
        let Some(BlockItem { key, block }) = self.block_items.get_mut(item) else {
            return;
        };
        let regrouped = delta.group.is_some();
        delta.apply_to_block(block);
        let Some(entry) = self
            .transcript
            .iter_mut()
            .rev()
            .find(|entry| entry.id.as_ref() == Some(&*key))
        else {
            return;
        };
        // The title is drawn apart from the body, as `apply_block` draws it.
        let title = std::mem::take(&mut block.title);
        let mut text = bounded_terminal_text(&super::block_text(block), MAX_ENTRY_BYTES);
        block.title = title;
        if !block.title.is_empty() {
            entry.title = Some(bounded_title(&block.title));
        }
        if regrouped && let Some(value) = &block.group {
            entry.group = Some(BlockKey {
                capability: Arc::clone(&key.capability),
                value: value.clone(), // rules-allow: the entry key and the block each own the group
            });
        }
        entry.role = Some(block.role);
        entry.symbol.clone_from(&block.symbol); // rules-allow: the entry keeps the block's symbol beside the retained block copy
        entry.format = block.format;
        entry.tone = block.tone.into();
        entry.pending = block.state == FrontendBlockState::Pending;
        entry.detail = (entry.pending
            && matches!(
                block.role,
                FrontendBlockRole::Tool | FrontendBlockRole::WebSearch
            )
            && !text.is_empty())
        .then(|| std::mem::take(&mut text));
        entry.text = text;
        entry.rendered = None;
        entry.stream = None;
    }

    fn push(&mut self, text: impl AsRef<str>, tone: TranscriptTone) {
        let text = bounded_terminal_text(text.as_ref(), MAX_ENTRY_BYTES);
        self.push_entry(text, tone);
    }

    fn push_entry(&mut self, text: String, tone: TranscriptTone) {
        self.push_titled_entry(None, text, tone);
    }

    /// Adds a titled block, such as a downloaded file's text under its name.
    fn push_titled(&mut self, title: &str, text: &str, tone: TranscriptTone) {
        let text = bounded_terminal_text(text, MAX_ENTRY_BYTES);
        self.push_titled_entry(Some(bounded_title(title)), text, tone);
    }

    fn push_titled_entry(&mut self, title: Option<String>, text: String, tone: TranscriptTone) {
        if text.is_empty() {
            return;
        }
        self.transcript.push_back(TranscriptEntry {
            serial: reader::next_serial(),
            id: None,
            group: None,
            title,
            role: None,
            symbol: None,
            detail: None,
            text,
            format: FrontendBlockFormat::PlainText,
            tone,
            pending: false,
            final_answer: false,
            recorded_at_ms: None,
            inline_timestamp: false,
            rendered: None,
            stream: None,
        });
        self.trim_transcript(Evict::Oldest);
    }

    /// Evicts entries from the `evict` end down to [`MAX_TRANSCRIPT_ENTRIES`], forgetting
    /// the block items no remaining entry draws.
    fn trim_transcript(&mut self, evict: Evict) {
        while self.transcript.len() > MAX_TRANSCRIPT_ENTRIES {
            let entry = match evict {
                Evict::Oldest => self.transcript.pop_front(),
                Evict::Newest => self.transcript.pop_back(),
            };
            if let Some(TranscriptEntry { id: Some(id), .. }) = entry
                && !self
                    .transcript
                    .iter()
                    .any(|entry| entry.id.as_ref() == Some(&id))
            {
                self.block_items.retain(|_, item| item.key != id);
            }
        }
    }

    fn finish_turn(&mut self, turn_id: &str) {
        self.active_turns.retain(|active| **active != *turn_id);
        self.approvals
            .retain(|request| *request.turn_id != *turn_id);
        self.sync_attention_approvals();
        if self.active_turns.is_empty() {
            self.turn_started_at = None;
            self.reasoning_title = None;
        }
        self.restore_draft();
    }

    fn open_diff_preview(&mut self, title: &str, text: &str) {
        self.picker = None;
        self.capability_overlay = None;
        self.preview = Some(PreviewState::diff(title, text));
    }
}

fn latest_summary_line(text: &str) -> Option<String> {
    mobius::protocol::latest_reasoning_summary(text, |line| {
        if let Some(bold) = line.strip_prefix("**") {
            let (title, suffix) = bold.split_once("**")?;
            Some(format!("{title}{suffix}").into())
        } else {
            Some(line.into())
        }
    })
}

fn compact_tool_detail(value: &str) -> String {
    let mut lines = value.lines();
    let mut compact = lines
        .by_ref()
        .take(MAX_TOOL_DETAIL_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if lines.next().is_some() {
        compact.push_str("\n…");
    }
    bounded_terminal_text(&compact, MAX_TOOL_DETAIL_BYTES)
}

fn bounded_title(value: &str) -> String {
    let mut value = crate::frontend::terminal::terminal_line(value);
    truncate_bytes(&mut value, MAX_TITLE_BYTES);
    value
}

#[cfg(test)]
mod tests;
