use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{DisableMouseCapture, Event as TerminalEvent};
use ratatui::crossterm::event::{KeyCode, KeyEventKind};
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::crossterm::{SynchronizedUpdate, execute};
use ratatui::{TerminalOptions, Viewport as RatatuiViewport};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt as _;
use tokio::time::MissedTickBehavior;

use super::clipboard::{
    ClipboardPreparation, ClipboardUploads, UploadCandidate, prepare_clipboard,
};
use super::editor_pane::{
    ClosedEditor, EditorEvent, EditorPane, EditorSource, OpenEditorRequest, RemoteFileBacking,
    initial_editor_size,
};
use super::events::{handle_gateway_event, handle_gateway_history};
use super::input::UiAction;
use super::links::{self, FileOpenRoute, LinkTarget, RemoteFileTarget};
use super::{
    Evict, InputDraft, PendingRemoteFileOpen, PendingRemoteFileSave, TranscriptTone, TuiState,
};
use crate::frontend::apple_titles;
use crate::frontend::catalog::{GatewayAction, UiCatalog, is_background_jobs};
use crate::frontend::gateway_actions::{ResponseSeverity, prepare, render_response};
use crate::frontend::inline::InlineViewport;
use crate::frontend::terminal::{Screen, ScreenMode, TerminalGuard, next_input_batch, screen_mode};
use crate::frontend::terminal_status::TerminalStatusReporter;
use crate::frontend::{FrontendExit, bots, extensions, gateway, resume, setup};
use mobius::backend::checkpoint::{ExecutionOutcome, SessionKind};
use mobius::protocol::{
    Event, EventMsg, FrontendEvent, MessageAuthor, ModelInfo, Op, SessionFileReference,
};
use mobius::{Error, Result};
use mobius_gateway::client::{GatewayEvents, GatewaySender};
use mobius_gateway::wire::{
    BotRecord, ClientMessage, GitDiffScope, HistoryCursor, ReadyPayload, ServerMessage,
    SessionActivityState, SessionReadyPayload, SessionRecord, WorkspaceFileScope,
    apply_session_changes,
};

/// Spinner and loader frames while a turn works; otherwise the screen redraws only on input
/// or gateway events.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
/// Waits between reconnect probes after a disconnect; the last repeats.
const RECONNECT_BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];
const RECONNECT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const CLEAR_SCREEN_AND_SCROLLBACK: &str = "\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H";
const MAX_REMOTE_EDITOR_BYTES: usize = 16 * 1024 * 1024;
const MAX_REMOTE_WRITE_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
struct PendingSessionCreation {
    request_id: Arc<str>,
    clear: bool,
}

async fn await_optional<T>(
    receiver: &mut Option<tokio::sync::oneshot::Receiver<T>>,
) -> std::result::Result<T, tokio::sync::oneshot::error::RecvError> {
    let Some(receiver) = receiver else {
        return std::future::pending().await;
    };
    receiver.await
}

async fn copy_status(receiver: &mut Option<super::clipboard::CopyResult>) -> String {
    match await_optional(receiver).await {
        Ok(Ok(())) => "Copied · Esc clears selection".into(),
        Ok(Err(error)) => format!("Copy failed: {error}"),
        Err(_) => "Copy worker stopped".into(),
    }
}

async fn recv_editor_event(editor: &mut Option<EditorPane>) -> Option<EditorEvent> {
    match editor.as_mut() {
        Some(pane) => pane.next_event().await,
        None => std::future::pending().await,
    }
}

/// Owns either an alternate-screen fullscreen terminal or an inline primary-screen viewport.
enum ChatTerminal {
    Alternate {
        terminal: Screen,
        guard: TerminalGuard,
    },
    Inline {
        terminal: Screen,
        viewport: InlineViewport,
        _guard: TerminalGuard,
    },
}

impl ChatTerminal {
    fn open(mouse_capture: bool) -> Result<Self> {
        match screen_mode() {
            ScreenMode::Alternate => {
                let mut guard = TerminalGuard::alternate()?;
                guard.set_mouse_capture(mouse_capture)?;
                let terminal = Screen::new(CrosstermBackend::new(io::stdout()))?;
                // The input reader already owns terminal replies when entering from a draft.
                // Clearing this fresh fullscreen buffer needs no cursor-position query.
                execute!(io::stdout(), Clear(ClearType::All))?;
                Ok(Self::Alternate { terminal, guard })
            }
            ScreenMode::Inline => {
                let guard = TerminalGuard::inline()?;
                let (cols, rows) = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
                let viewport = InlineViewport::new(cols, rows, 5);
                let terminal = Screen::with_options(
                    CrosstermBackend::new(io::stdout()),
                    TerminalOptions {
                        viewport: RatatuiViewport::Fixed(viewport.area()),
                    },
                )?;
                Ok(Self::Inline {
                    terminal,
                    viewport,
                    _guard: guard,
                })
            }
        }
    }

    fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Alternate { terminal, .. } => terminal
                .size()
                .map_or((80, 24), |size| (size.width, size.height)),
            Self::Inline { .. } => ratatui::crossterm::terminal::size().unwrap_or((80, 24)),
        }
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
        match self {
            Self::Alternate { guard, .. } => guard.set_mouse_capture(enabled),
            Self::Inline { .. } => Ok(()),
        }
    }

    /// Borrows a fullscreen `Screen` for modal sub-views (`/resume`, `/bots`, `/extensions`,
    /// `/gateway`, `/setup`), temporarily entering alternate screen in inline mode so primary
    /// scrollback is restored intact on return.
    fn subscreen(&mut self) -> Result<Subscreen<'_>> {
        match self {
            Self::Alternate { .. } => Ok(Subscreen {
                parent: self,
                temporary: None,
            }),
            Self::Inline { .. } => {
                execute!(io::stdout(), EnterAlternateScreen, Clear(ClearType::All))?;
                let screen = Screen::new(CrosstermBackend::new(io::stdout()))?;
                Ok(Subscreen {
                    parent: self,
                    temporary: Some(screen),
                })
            }
        }
    }
}

impl Drop for ChatTerminal {
    fn drop(&mut self) {
        if let Self::Inline { viewport, .. } = self {
            drop(viewport.clear_for_exit(&mut io::stdout()));
        }
    }
}

struct Subscreen<'a> {
    parent: &'a mut ChatTerminal,
    temporary: Option<Screen>,
}

impl Subscreen<'_> {
    fn screen(&mut self) -> &mut Screen {
        if let Some(screen) = self.temporary.as_mut() {
            return screen;
        }
        match self.parent {
            ChatTerminal::Alternate { terminal, .. } | ChatTerminal::Inline { terminal, .. } => {
                terminal
            }
        }
    }
}

impl Drop for Subscreen<'_> {
    fn drop(&mut self) {
        if self.temporary.take().is_some() {
            drop(execute!(
                io::stdout(),
                Print("\x1b[r"),
                DisableMouseCapture,
                LeaveAlternateScreen
            ));
            if let ChatTerminal::Inline { viewport, .. } = self.parent {
                viewport.force_redraw();
            }
        }
    }
}

fn warm_highlighter_once() {
    static HIGHLIGHT_WARM: std::sync::Once = std::sync::Once::new();
    HIGHLIGHT_WARM.call_once(|| {
        drop(
            std::thread::Builder::new()
                .name("mobius-highlight-warm".into())
                .spawn(super::highlight::warm),
        );
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "gateway frame handling keeps active frontend state explicit"
)]
async fn handle_gateway_event_stream(
    event: mobius_gateway::Result<Option<mobius_gateway::wire::ServerFrame>>,
    sender: &GatewaySender,
    terminal_size: (u16, u16),
    gateway: &mut ReadyPayload,
    session: &mut SessionReadyPayload,
    catalog: &mut UiCatalog,
    state: &mut TuiState,
    uploads: &mut ClipboardUploads,
    pending_session_creation: &mut Option<PendingSessionCreation>,
    clipboard_preparation: &mut Option<ClipboardPreparation>,
    replaying: &mut bool,
    events_open: &mut bool,
    workspace_reference_open: bool,
) -> Option<(FrontendExit, bool)> {
    match event {
        Ok(Some(frame)) => {
            *replaying &= !replay_complete(&frame.message, &session.session.session_id);
            let message = refresh_workspace(
                sender,
                frame.message,
                session,
                catalog,
                state,
                !*replaying,
                workspace_reference_open,
            )
            .await?;
            if let Some(done) = handle_incoming_message(
                message,
                sender,
                terminal_size,
                gateway,
                session,
                state,
                uploads,
                pending_session_creation,
            )
            .await
            {
                return Some(done);
            }
            request_git_summary(sender, &session.session.session_id, state).await;
            None
        }
        closed => {
            disconnect(
                state,
                uploads,
                clipboard_preparation,
                replaying,
                closed.err().map_or_else(
                    || "gateway disconnected · reconnecting".into(),
                    |error| error.to_string(),
                ),
            );
            *events_open = false;
            None
        }
    }
}

fn captures_mouse(state: &TuiState) -> bool {
    state
        .preview
        .as_ref()
        .is_none_or(|preview| !matches!(preview.content, super::PreviewContent::Snapshot(_)))
}

/// Inspects a raw terminal input batch for resize and interaction signals before dispatch.
fn inspect_input_batch(
    batch: &[Result<TerminalEvent>],
    state: &mut TuiState,
    input_dirty: &mut bool,
) -> bool {
    let resized = batch
        .iter()
        .any(|event| matches!(event, Ok(TerminalEvent::Resize(_, _))));
    let interacted = batch.iter().any(|event| {
        matches!(event, Ok(TerminalEvent::Key(key)) if key.kind != KeyEventKind::Release)
            || matches!(
                event,
                Ok(TerminalEvent::Paste(_) | TerminalEvent::FocusGained)
            )
    });
    if interacted && state.clear_turn_outcome() {
        *input_dirty = true;
    }
    resized
}

async fn restore_opening(
    sender: &GatewaySender,
    gateway: &ReadyPayload,
    session: &SessionReadyPayload,
    state: &mut TuiState,
    opening: crate::frontend::Opening,
) {
    state.restore_unsent(opening.draft);
    if let Some(message) = opening.first_message {
        let draft = InputDraft {
            cursor: message.text.len(),
            text: message.text.clone(), // rules-allow: keep the first draft recoverable until the submission is acknowledged
            ..Default::default()
        };
        send_and_report(
            sender,
            &session.session.session_id,
            Op::Message { message },
            state,
            Some(draft),
        )
        .await;
        sync_session_title(state, session, gateway);
    }
    if opening.choose_bot && gateway.bots.len() > 1 {
        choose_bot(
            gateway,
            session,
            session
                .workspace
                .as_ref()
                .map(|workspace| workspace.path.as_path()),
            false,
            state,
        );
    }
}

pub(in crate::frontend) async fn run(
    sender: GatewaySender,
    mut events: GatewayEvents,
    gateway: &mut ReadyPayload,
    session: &mut SessionReadyPayload,
    mut catalog: UiCatalog,
    gateway_endpoint: String,
    opening: crate::frontend::Opening,
) -> Result<(FrontendExit, GatewaySender, GatewayEvents)> {
    warm_highlighter_once();
    let mut terminal = ChatTerminal::open(true)?;
    let mut state = TuiState::new(
        &catalog,
        catalog.workspace().map(std::path::Path::to_path_buf),
        ModelInfo::default(),
        Arc::default(),
        String::new(),
    );
    sync_session(&mut state, session, gateway)?;
    restore_opening(&sender, gateway, session, &mut state, opening).await;
    let mut reconnect_attempt = 0_usize;
    let mut uploads = ClipboardUploads::default();
    let mut animation = tokio::time::interval(ANIMATION_INTERVAL);
    animation.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events_open = true;
    let mut dirty = true;
    // Frames are drawn only once the session's replay completes (or the gateway disconnects).
    let mut replaying = true;
    let exit;
    let mut clear_on_exit = false;
    let mut pending_session_creation = None;
    let mut clipboard_preparation = None;
    let mut pending_title_generation = None;
    let mut workspace_reference_open = false;
    let mut last_size = terminal.dimensions();
    let mut terminal_status = TerminalStatusReporter::default();
    // Show the composer immediately while historical events hydrate in order.
    draw(
        &mut terminal,
        &mut state,
        &catalog,
        &mut last_size,
        &mut terminal_status,
    )?;
    let mut next_frame = super::frames::Pacer::new(Instant::now());
    state.git_diff_refresh = session.git.is_some();
    request_git_summary(&sender, &session.session.session_id, &mut state).await;

    'ui: loop {
        draw_if_dirty(
            &mut terminal,
            &mut state,
            &catalog,
            &mut dirty,
            replaying,
            &mut next_frame,
            &mut last_size,
            &mut terminal_status,
        )?;
        let redraw_deadline = next_redraw_deadline(dirty, replaying, &next_frame, &state);
        tokio::select! {
            () = sleep_until_optional(redraw_deadline), if redraw_deadline.is_some() => {
                wake_redraw(&mut dirty, replaying, &mut next_frame);
            }
            event = events.next(), if events_open => {
                if let Some((next_exit, should_clear)) = handle_gateway_event_stream(
                    event,
                    &sender,
                    terminal.dimensions(),
                    gateway,
                    session,
                    &mut catalog,
                    &mut state,
                    &mut uploads,
                    &mut pending_session_creation,
                    &mut clipboard_preparation,
                    &mut replaying,
                    &mut events_open,
                    workspace_reference_open,
                )
                .await
                {
                    clear_on_exit |= should_clear;
                    exit = next_exit;
                    break 'ui;
                }
                poll_auto_title(&mut pending_title_generation, &mut state, session, gateway);
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            batch = next_input_batch() => {
                let mut input_dirty = false;
                let resized = inspect_input_batch(&batch, &mut state, &mut input_dirty);
                if let Some(next_exit) = handle_terminal_input(
                    batch,
                    &mut terminal,
                    &sender,
                    &mut events,
                    gateway,
                    session,
                    &catalog,
                    &gateway_endpoint,
                    &mut state,
                    &uploads,
                    &mut pending_session_creation,
                    &mut clipboard_preparation,
                    &mut input_dirty,
                ).await? {
                    exit = next_exit;
                    break 'ui;
                }
                mark_input_dirty(resized, input_dirty, &mut dirty, replaying, &mut next_frame);
                maybe_prewarm_title(&mut state, session, gateway);
                request_open_reference_inventory(
                    &sender, session, events_open, &mut workspace_reference_open, &mut state,
                ).await;
            }
            generated = await_optional(&mut pending_title_generation), if pending_title_generation.is_some() => {
                pending_title_generation = None;
                apply_generated_title(generated, &sender, gateway, session, &mut state).await;
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            result = await_optional(&mut clipboard_preparation), if clipboard_preparation.is_some() => {
                clipboard_preparation = None;
                handle_clipboard_preparation(
                    result,
                    &sender,
                    &session.session.session_id,
                    &mut state,
                    &mut uploads,
                ).await;
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            _ = animation.tick(), if state.is_animating() => {
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            status = copy_status(&mut state.clipboard_copy), if state.clipboard_copy.is_some() => {
                state.clipboard_copy = None;
                state.reader.status(status);
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            editor_event = recv_editor_event(&mut state.editor), if state.editor.is_some() => {
                handle_editor_event(
                    editor_event,
                    &sender,
                    &session.session.session_id,
                    &mut state,
                )
                .await;
                mark_dirty(&mut dirty, replaying, &mut next_frame);
            }
            () = sleep_until_optional(state.reconnect_at), if state.reconnect_at.is_some() => {
                if let Some(next_exit) =
                    probe_reconnect(&gateway_endpoint, &mut state, &mut reconnect_attempt).await
                {
                    exit = next_exit;
                    break 'ui;
                }
            }
        }
        terminal.set_mouse_capture(captures_mouse(&state))?;
    }
    drop(pending_title_generation);
    drop(clipboard_preparation);
    drop(terminal);
    if clear_on_exit {
        execute!(io::stdout(), Print(CLEAR_SCREEN_AND_SCROLLBACK))?;
    }
    Ok((exit, sender, events))
}

/// Result of the pre-session new-chat composer.
#[derive(Debug)]
pub(crate) enum NewChatOutcome {
    /// A new session was created with the user's first message.
    Started(Box<(SessionReadyPayload, mobius::protocol::MessageSubmission)>),
    /// The user chose an existing session from Tasks Centre or Resume.
    Resume(mobius::SessionId),
}

/// Uses the regular composer and Bot picker while the first message has no session yet.
pub(crate) async fn compose_new_chat(
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    endpoint: &str,
    mut workspace: PathBuf,
    mut bot_id: Arc<str>,
    mut explicit_workspace: bool,
) -> Result<Option<NewChatOutcome>> {
    use mobius_gateway::wire::RouteTarget;
    let mut terminal = ChatTerminal::open(false)?;
    let mut catalog = UiCatalog::for_new_chat(&workspace)?;
    let mut state = TuiState {
        tab_title: "New chat".into(),
        ..TuiState::default()
    };
    let mut explicit_bot = false;
    let mut title_prewarmed = false;
    state
        .tasks_centre
        .sync(&gateway.sessions, &gateway.bots, None, None);
    let mut animation = tokio::time::interval(ANIMATION_INTERVAL);
    animation.set_missed_tick_behavior(MissedTickBehavior::Skip);
    if !gateway
        .agent_catalog
        .auto_routing
        .targets
        .contains(&RouteTarget::Bot)
        && gateway.bots.len() > 1
    {
        state.open_bot_picker(&gateway.bots, Some(&workspace), &bot_id, false);
    }
    let mut last_size = terminal.dimensions();
    let mut terminal_status = TerminalStatusReporter::default();
    loop {
        let targets = &gateway.agent_catalog.auto_routing.targets;
        state.cwd = if !explicit_workspace && targets.contains(&RouteTarget::Workspace) {
            "Auto workspace".into()
        } else {
            crate::frontend::terminal_text(&workspace.display().to_string())
        };
        state.agent_summary = if !explicit_bot && targets.contains(&RouteTarget::Bot) {
            "Auto Bot".into()
        } else {
            gateway.bots.iter().find(|b| b.id == bot_id).map_or_else(
                || "Bot".into(),
                |b| format!("@{}", crate::frontend::terminal_text(&b.handle)),
            )
        };
        draw(
            &mut terminal,
            &mut state,
            &catalog,
            &mut last_size,
            &mut terminal_status,
        )?;
        let batch = tokio::select! {
            batch = next_input_batch() => batch,
            _ = animation.tick(), if state.is_animating() => continue,
            event = events.next() => {
                let frame = event.map_err(crate::gateway_error)?.ok_or_else(|| Error::Stopped("gateway disconnected while composing".into()))?;
                match frame.message {
                    ServerMessage::Ready { payload } => {
                        gateway.update(payload);
                        state
                            .tasks_centre
                            .sync(&gateway.sessions, &gateway.bots, None, None);
                    }
                    ServerMessage::Sessions { sessions, .. } => {
                        gateway.sessions = sessions;
                        state
                            .tasks_centre
                            .sync(&gateway.sessions, &gateway.bots, None, None);
                    }
                    ServerMessage::SessionsChanged { sessions, .. } => {
                        apply_session_changes(&mut gateway.sessions, sessions);
                        state
                            .tasks_centre
                            .sync(&gateway.sessions, &gateway.bots, None, None);
                    }
                    _ => {}
                }
                continue;
            }
        };
        for event in batch {
            let mut dirty = false;
            let action = terminal_action(event?, &mut state, &catalog, &mut dirty);
            if !title_prewarmed && !state.composer.text.trim().is_empty() {
                title_prewarmed = true;
                apple_titles::prewarm("new-chat");
            }
            match action {
                UiAction::Exit => return Ok(None),
                UiAction::Resume(session_id) => {
                    return Ok(Some(NewChatOutcome::Resume(session_id)));
                }
                UiAction::ResumePicker => {
                    let context = resume::ResumeContext {
                        current_session_id: None,
                        current_workspace_id: None,
                        current_cwd: Some(workspace.display().to_string()),
                    };
                    let mut sub = terminal.subscreen()?;
                    let result = resume::run(sub.screen(), sender, events, gateway, context).await;
                    drop(sub);
                    match result {
                        Ok(Some(chosen)) => return Ok(Some(NewChatOutcome::Resume(chosen))),
                        Ok(None) => {
                            state
                                .tasks_centre
                                .sync(&gateway.sessions, &gateway.bots, None, None);
                        }
                        Err(error) => state.push(error.to_string(), TranscriptTone::Error),
                    }
                }
                UiAction::TasksCentre => {
                    if state.tasks_centre.open {
                        state.tasks_centre.close();
                    } else {
                        state
                            .tasks_centre
                            .sync(&gateway.sessions, &gateway.bots, None, None);
                        state.tasks_centre.open();
                    }
                }
                UiAction::SetSessionPinned { session_id, pinned } => {
                    let request_id: Arc<str> = crate::fresh_id();
                    if let Err(error) = sender
                        .send(ClientMessage::SetSessionPinned {
                            request_id,
                            session_id,
                            pinned,
                        })
                        .await
                    {
                        state.push(error.to_string(), TranscriptTone::Error);
                    }
                }
                UiAction::GatewaySettings => {
                    let mut sub = terminal.subscreen()?;
                    let changed = open_gateway_settings(
                        sub.screen(),
                        endpoint,
                        &mut state,
                        sender,
                        events,
                        gateway,
                    )
                    .await;
                    drop(sub);
                    if changed {
                        return Err(Error::Stopped(
                            "gateway changed while composing a new chat".into(),
                        ));
                    }
                }
                UiAction::Bots => {
                    state.open_bot_picker(&gateway.bots, Some(&workspace), &bot_id, false);
                }
                UiAction::ChooseBot {
                    workspace: Some(path),
                    ..
                } => {
                    workspace = path;
                    explicit_workspace = true;
                    catalog = UiCatalog::for_new_chat(&workspace)?;
                }
                UiAction::CreateSession { bot_id: chosen, .. } => {
                    bot_id = chosen;
                    explicit_bot = true;
                }
                UiAction::Submit(op) => {
                    if let Op::Message { message } = *op {
                        let auto = gateway
                            .agent_catalog
                            .auto_routing
                            .targets
                            .iter()
                            .copied()
                            .filter(|t| match t {
                                RouteTarget::Bot => !explicit_bot,
                                RouteTarget::Workspace => !explicit_workspace,
                            })
                            .collect();
                        let response = crate::frontend::request(
                            sender,
                            events,
                            Some(gateway),
                            |request_id| ClientMessage::CreateSession {
                                request_id,
                                workspace: workspace.clone(), // rules-allow: the draft retains its selection if the gateway rejects creation
                                bot_id: Arc::clone(&bot_id),
                                auto,
                                prompt: Some(message.text.clone()), // rules-allow: routing sees the text before the actual submission
                            },
                            crate::command::session_opened,
                        )
                        .await;
                        match response {
                            Ok(opened) => {
                                return Ok(Some(NewChatOutcome::Started(Box::new((
                                    opened, message,
                                )))));
                            }
                            Err(error) => {
                                state.restore_unsent(Some(message.text));
                                state.push(error.to_string(), TranscriptTone::Error);
                            }
                        }
                    }
                }
                UiAction::PasteClipboard => state.push(
                    "Use terminal paste for text. Attach files once the chat opens.",
                    TranscriptTone::Neutral,
                ),
                _ => {}
            }
        }
    }
}

async fn request_open_reference_inventory(
    sender: &GatewaySender,
    session: &SessionReadyPayload,
    events_open: bool,
    was_open: &mut bool,
    state: &mut TuiState,
) {
    let reference_open = !state.reference_menu_dismissed
        && super::references::active_reference_token(
            &state.composer.text,
            state.composer.cursor,
            '@',
        )
        .is_some();
    if session.workspace.is_some() && events_open && reference_open && !*was_open {
        request_workspace_inventory(sender, &session.session.session_id, state).await;
    }
    *was_open = reference_open;
}

/// Applies workspace inventory updates and returns every other message for normal handling.
async fn refresh_workspace(
    sender: &GatewaySender,
    message: ServerMessage,
    session: &SessionReadyPayload,
    catalog: &mut UiCatalog,
    state: &mut TuiState,
    live: bool,
    reference_open: bool,
) -> Option<ServerMessage> {
    let session_id = &session.session.session_id;
    let message = match message {
        ServerMessage::WorkspaceFiles {
            session_id: actual,
            files,
            ..
        } if &actual == session_id => {
            catalog.set_workspace_paths(files.into_iter().map(|file| file.path));
            state.reference_cache = None;
            return None;
        }
        message => message,
    };
    if session.workspace.is_some()
        && live
        && reference_open
        && refresh_workspace_inventory(&message, session_id, reference_open)
    {
        request_workspace_inventory(sender, session_id, state).await;
    }
    state.git_diff_refresh |= live
        && session.git.is_some()
        && (refresh_workspace_inventory(&message, session_id, false)
            || matches!(&message, ServerMessage::SessionChanged { payload }
                if &payload.session.session_id == session_id));
    Some(message)
}

async fn request_git_summary(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    if !state.git_diff_refresh || !state.git_diff_requests.is_empty() {
        return;
    }
    state.git_diff_refresh = false;
    for (index, scope) in [GitDiffScope::Staged, GitDiffScope::Unstaged]
        .into_iter()
        .enumerate()
    {
        let request_id: Arc<str> = crate::fresh_id();
        if sender
            .send(ClientMessage::GetGitDiff {
                request_id: Arc::clone(&request_id),
                session_id: session_id.share(),
                scope,
                totals: true,
            })
            .await
            .is_ok()
        {
            state.git_diff_requests.insert(request_id, index);
        } else if let Some(totals) = state.git_diff.get_mut(index) {
            *totals = None;
        }
    }
}

async fn request_workspace_inventory(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    if let Err(error) = sender
        .send(ClientMessage::ListWorkspaceFiles {
            request_id: crate::fresh_id(),
            session_id: session_id.share(),
            scope: WorkspaceFileScope::All,
        })
        .await
    {
        state.push(error.to_string(), TranscriptTone::Error);
    }
}

fn refresh_workspace_inventory(
    message: &ServerMessage,
    session_id: &mobius::SessionId,
    reference_open: bool,
) -> bool {
    matches!(message, ServerMessage::AgentEvent { session_id: actual, record, .. }
        if actual == session_id && (matches!(record.event.msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
            || reference_open && matches!(record.event.msg, EventMsg::ToolCallEnd(_))))
}

#[expect(
    clippy::too_many_arguments,
    reason = "terminal input dispatch keeps the active frontend state explicit"
)]
async fn handle_terminal_input(
    batch: Vec<Result<TerminalEvent>>,
    terminal: &mut ChatTerminal,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    session: &SessionReadyPayload,
    catalog: &UiCatalog,
    gateway_endpoint: &str,
    state: &mut TuiState,
    uploads: &ClipboardUploads,
    pending_session_creation: &mut Option<PendingSessionCreation>,
    clipboard_preparation: &mut Option<ClipboardPreparation>,
    dirty: &mut bool,
) -> Result<Option<FrontendExit>> {
    for event in batch {
        let event = event?;
        let draft = matches!(
            &event,
            TerminalEvent::Key(key) if key.code == KeyCode::Enter
                && state.picker.is_none()
                && state.preview.is_none()
                && state.capability_overlay.is_none()
                && !state.tasks_centre.open
                && !state.editor_focused()
        )
        .then(|| state.snapshot_input_draft());
        let action = terminal_action(event, state, catalog, dirty);
        match action {
            UiAction::None => {}
            UiAction::OpenLink(href) => {
                open_transcript_link(&href, terminal, sender, session, gateway_endpoint, state)
                    .await;
                *dirty = true;
            }
            UiAction::CloseEditor => {
                close_open_editor(sender, &session.session.session_id, state).await;
                *dirty = true;
            }
            UiAction::CopyTranscript(text) => {
                if std::env::var_os("SSH_CONNECTION").is_some()
                    || std::env::var_os("SSH_TTY").is_some()
                {
                    match super::clipboard::terminal_copy(&text) {
                        Ok(sequence) => {
                            execute!(io::stdout(), Print(sequence))?;
                            state
                                .reader
                                .status("Copy requested from terminal · paste to verify".into());
                        }
                        Err(error) => state.reader.status(error),
                    }
                } else {
                    match super::clipboard::copy_text(text) {
                        Ok(receiver) => state.clipboard_copy = Some(receiver),
                        Err(error) => state.reader.status(error),
                    }
                }
                *dirty = true;
            }
            UiAction::PasteClipboard => {
                paste_clipboard(state, uploads, clipboard_preparation);
            }
            UiAction::Exit => {
                interrupt_active_turn(sender, &session.session.session_id, state).await;
                return Ok(Some(FrontendExit::Exit));
            }
            UiAction::ChooseBot {
                workspace,
                explicit_workspace,
                clear,
            } => {
                if !gateway.agent_catalog.auto_routing.targets.is_empty() {
                    return Ok(Some(FrontendExit::NewChat {
                        workspace,
                        explicit_workspace,
                    }));
                }
                choose_bot(gateway, session, workspace.as_deref(), clear, state);
                *dirty = true;
            }
            UiAction::CreateSession {
                workspace,
                bot_id,
                clear,
            } => {
                *pending_session_creation =
                    create_session(sender, workspace.to_path_buf(), bot_id, clear, state).await;
            }
            UiAction::Submit(op) => {
                send_and_report(sender, &session.session.session_id, *op, state, draft).await;
                sync_session_title(state, session, gateway);
            }
            UiAction::Resume(session_id) => return Ok(Some(FrontendExit::Resume(session_id))),
            UiAction::ResumePicker => {
                let mut sub = terminal.subscreen()?;
                let exit =
                    open_resume_picker(sub.screen(), sender, events, gateway, session, state).await;
                drop(sub);
                if let Some(exit) = exit {
                    return Ok(Some(exit));
                }
                *dirty = true;
            }
            UiAction::TasksCentre => {
                if state.tasks_centre.open {
                    state.tasks_centre.close();
                } else {
                    sync_tasks_centre(state, session, gateway);
                    state.tasks_centre.open();
                }
                *dirty = true;
            }
            UiAction::SetSessionPinned { session_id, pinned } => {
                let request_id: Arc<str> = crate::fresh_id();
                if let Err(error) = sender
                    .send(ClientMessage::SetSessionPinned {
                        request_id,
                        session_id,
                        pinned,
                    })
                    .await
                {
                    state.push(error.to_string(), TranscriptTone::Error);
                }
                *dirty = true;
            }
            UiAction::Gateway(action) => {
                send_gateway_action(sender, &session.session.session_id, action, state).await;
            }
            UiAction::Download(file) => {
                start_file_download(sender, &session.session.session_id, file, state).await;
            }
            UiAction::Events => {
                state.open_background_approvals(&gateway.background_approvals, &gateway.bots);
            }
            UiAction::Conversation => {
                let bot = session_bot(gateway, session)?;
                return Ok(Some(FrontendExit::Resume(
                    bot.conversation_session_id.share(),
                )));
            }
            UiAction::ReassignBot => {
                state.open_reassign_bot_picker(&gateway.bots, &session.session.context.owner_id);
            }
            UiAction::Branches => state.open_branch_picker(session.git.as_ref()),
            UiAction::ConfirmDelete => state.confirm_delete_current_session(),
            UiAction::ConfirmDeleteFile(file) => state.confirm_delete_file(file),
            UiAction::Queued => state.open_queued_messages(),
            UiAction::LoadEarlierHistory => {
                request_earlier_history(sender, &session.session.session_id, state).await;
            }
            UiAction::GatewaySettings => {
                let mut sub = terminal.subscreen()?;
                let changed = open_gateway_settings(
                    sub.screen(),
                    gateway_endpoint,
                    state,
                    sender,
                    events,
                    gateway,
                )
                .await;
                drop(sub);
                if changed {
                    return Ok(Some(FrontendExit::Reconnect {
                        draft: Some(std::mem::take(&mut state.composer.text))
                            .filter(|draft| !draft.is_empty()),
                    }));
                }
                *dirty = true;
            }
            UiAction::Extensions => {
                let mut sub = terminal.subscreen()?;
                open_extensions(sub.screen(), sender, events, gateway, session, state).await;
                drop(sub);
                *dirty = true;
            }
            UiAction::Bots => {
                let mut sub = terminal.subscreen()?;
                let exit = open_bots(sub.screen(), sender, events, gateway, session, state).await;
                drop(sub);
                if let Some(exit) = exit {
                    return Ok(Some(exit));
                }
                *dirty = true;
            }
            UiAction::Setup { mode, provider } => {
                let mut sub = terminal.subscreen()?;
                let result = setup::run_bot(
                    sub.screen(),
                    mode,
                    provider.as_deref(),
                    sender,
                    events,
                    gateway,
                    &session.session.context.owner_id,
                )
                .await;
                drop(sub);
                refresh_session_info(state, session, gateway);
                if let Err(error) = result {
                    state.push(error.to_string(), TranscriptTone::Error);
                }
                *dirty = true;
            }
        }
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "incoming gateway dispatch keeps active frontend state explicit"
)]
async fn handle_incoming_message(
    message: ServerMessage,
    sender: &GatewaySender,
    terminal_size: (u16, u16),
    gateway: &mut ReadyPayload,
    session: &mut SessionReadyPayload,
    state: &mut TuiState,
    uploads: &mut ClipboardUploads,
    pending_session_creation: &mut Option<PendingSessionCreation>,
) -> Option<(FrontendExit, bool)> {
    if settle_session_deletion(&message, state) {
        return Some((FrontendExit::Fresh, true));
    }
    let session_opened = match &message {
        ServerMessage::SessionOpened { request_id, .. } => {
            matches_pending_session_creation(request_id, pending_session_creation.as_ref())
        }
        _ => false,
    };
    let should_clear = settle_session_creation(&message, pending_session_creation);
    if !handle_remote_file_message(&message, sender, terminal_size, state).await
        && !handle_file_download_message(&message, sender, state).await
        && let Some(message) =
            handle_upload_message(message, sender, state, uploads, &session.session.session_id)
                .await
        && let Some(exit) = handle_server_message(message, gateway, session, state, session_opened)
    {
        return Some((exit, should_clear));
    }
    state
        .requested_resume
        .take()
        .map(|request| (FrontendExit::Resume(request.session_id), true))
}

fn settle_session_deletion(message: &ServerMessage, state: &mut TuiState) -> bool {
    let Some(request_id) = state.deletion_request_id.as_deref() else {
        return false;
    };
    match message {
        ServerMessage::Accepted { request_id: actual } if actual.as_ref() == request_id => {
            state.deletion_request_id = None;
            true
        }
        ServerMessage::Rejected {
            request_id: actual, ..
        } if actual.as_ref() == request_id => {
            state.deletion_request_id = None;
            false
        }
        _ => false,
    }
}

fn matches_pending_session_creation(
    request_id: &str,
    pending: Option<&PendingSessionCreation>,
) -> bool {
    pending.is_some_and(|request| *request.request_id == *request_id)
}

fn choose_bot(
    gateway: &ReadyPayload,
    session: &SessionReadyPayload,
    workspace: Option<&Path>,
    clear: bool,
    state: &mut TuiState,
) {
    if gateway.bots.is_empty() {
        state.push(
            "create a Bot before starting another chat",
            TranscriptTone::Warning,
        );
        return;
    }
    state.open_bot_picker(
        &gateway.bots,
        workspace,
        &session.session.context.owner_id,
        clear,
    );
}

async fn create_session(
    sender: &GatewaySender,
    workspace: std::path::PathBuf,
    bot_id: Arc<str>,
    clear: bool,
    state: &mut TuiState,
) -> Option<PendingSessionCreation> {
    let request_id: Arc<str> = crate::fresh_id();
    let result = sender
        .send(ClientMessage::CreateSession {
            request_id: Arc::clone(&request_id),
            workspace,
            bot_id,
            auto: Default::default(),
            prompt: None,
        })
        .await;
    if let Err(error) = result {
        state.push(error.to_string(), TranscriptTone::Error);
        return None;
    }
    Some(PendingSessionCreation { request_id, clear })
}

fn settle_session_creation(
    message: &ServerMessage,
    pending: &mut Option<PendingSessionCreation>,
) -> bool {
    let Some(request) = pending.as_ref() else {
        return false;
    };
    let clear = match message {
        ServerMessage::SessionOpened { request_id, .. } if request_id == &request.request_id => {
            request.clear
        }
        ServerMessage::Rejected { request_id, .. } if **request_id == *request.request_id => false,
        _ => return false,
    };
    *pending = None;
    clear
}

fn replay_complete(message: &ServerMessage, session_id: &mobius::SessionId) -> bool {
    matches!(message, ServerMessage::SessionReplayComplete { session_id: actual, .. } if actual == session_id)
}

fn mark_dirty(dirty: &mut bool, replaying: bool, next_frame: &mut super::frames::Pacer) {
    *dirty = true;
    if !replaying {
        next_frame.request(Instant::now());
    }
}

fn mark_input_dirty(
    resized: bool,
    input_dirty: bool,
    dirty: &mut bool,
    replaying: bool,
    next_frame: &mut super::frames::Pacer,
) {
    if resized {
        *dirty = true;
        *next_frame = super::frames::Pacer::new(Instant::now());
    } else if input_dirty {
        mark_dirty(dirty, replaying, next_frame);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "frame pacing and terminal status updates share explicit render state"
)]
fn draw_if_dirty(
    terminal: &mut ChatTerminal,
    state: &mut TuiState,
    catalog: &UiCatalog,
    dirty: &mut bool,
    replaying: bool,
    next_frame: &mut super::frames::Pacer,
    last_size: &mut (u16, u16),
    terminal_status: &mut TerminalStatusReporter,
) -> Result<()> {
    if !*dirty || replaying {
        return Ok(());
    }
    let now = Instant::now();
    if now >= next_frame.deadline() {
        draw(terminal, state, catalog, last_size, terminal_status)?;
        *dirty = false;
        next_frame.presented(Instant::now());
    }
    Ok(())
}

fn draw(
    terminal: &mut ChatTerminal,
    state: &mut TuiState,
    catalog: &UiCatalog,
    last_size: &mut (u16, u16),
    terminal_status: &mut TerminalStatusReporter,
) -> Result<()> {
    let size = terminal.dimensions();
    let resized = size != *last_size;
    match terminal {
        ChatTerminal::Alternate { terminal, .. } => {
            io::stdout().sync_update(|stdout| -> Result<()> {
                if resized {
                    crate::frontend::terminal::redraw_screen(terminal)?;
                }
                terminal.draw(|frame| super::view::render(frame, state, catalog))?;
                let status = state.tab_status();
                terminal_status.sync(stdout, status, state.tab_title())?;
                Ok(())
            })??;
        }
        ChatTerminal::Inline {
            terminal, viewport, ..
        } => {
            draw_inline(terminal, viewport, size, state, catalog, terminal_status)?;
        }
    }
    *last_size = size;
    Ok(())
}

fn draw_inline(
    terminal: &mut Screen,
    viewport: &mut InlineViewport,
    (cols, rows): (u16, u16),
    state: &mut TuiState,
    catalog: &UiCatalog,
    terminal_status: &mut TerminalStatusReporter,
) -> Result<()> {
    let mut post_commit_serial = viewport.committed_serial();
    for entry in &state.transcript {
        if entry.serial <= post_commit_serial {
            continue;
        }
        if entry.pending {
            break;
        }
        post_commit_serial = entry.serial;
    }
    let desired_h =
        super::view::inline_desired_height(state, catalog, cols, rows, post_commit_serial);
    io::stdout().sync_update(|stdout| -> Result<()> {
        if viewport.sync_geometry(stdout, cols, rows, desired_h)? {
            terminal.resize(viewport.area())?;
        }
        for entry in &state.transcript {
            if entry.serial <= viewport.committed_serial() {
                continue;
            }
            if entry.pending {
                break;
            }
            let lines =
                super::reader::render_entry_for_scrollback(entry, cols, viewport.has_committed());
            if viewport.commit_lines(stdout, &lines)? {
                viewport.mark_committed(entry.serial);
            } else {
                break;
            }
        }
        let committed = viewport.committed_serial();
        terminal.draw(|frame| super::view::render_inline(frame, state, catalog, committed))?;
        let status = state.tab_status();
        terminal_status.sync(stdout, status, state.tab_title())?;
        Ok(())
    })??;
    Ok(())
}

/// Applies upload responses and returns every other message for normal handling.
async fn handle_upload_message(
    message: ServerMessage,
    sender: &GatewaySender,
    state: &mut TuiState,
    uploads: &mut ClipboardUploads,
    session_id: &mobius::SessionId,
) -> Option<ServerMessage> {
    if !uploads.claims(&message) {
        return Some(message);
    }
    match uploads.handle(message, session_id).await {
        Ok(advance) => {
            if let Some(attachment) = advance.attachment {
                state.composer.attachments.push(attachment);
            }
            if let Some(message) = advance.message
                && let Err(error) = sender.send(message).await
            {
                uploads.abort();
                state.push(error.to_string(), TranscriptTone::Error);
            }
        }
        Err(error) => state.push(error, TranscriptTone::Error),
    }
    state.upload_in_progress = uploads.is_active();
    None
}

fn handle_server_message(
    message: ServerMessage,
    gateway: &mut ReadyPayload,
    session: &mut SessionReadyPayload,
    state: &mut TuiState,
    session_opened: bool,
) -> Option<FrontendExit> {
    let session_id = &session.session.session_id;
    match message {
        ServerMessage::AgentEvent {
            session_id: actual,
            mut record,
            transcript,
            run_stats,
        } if &actual == session_id => {
            settle_message_draft(state, &record.event);
            enrich_resume_picker(
                &mut record.event.msg,
                &gateway.sessions,
                &gateway.bots,
                session
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.id.as_str()),
            );
            // The snapshot already contains current activity through this sequence.
            let live = record.sequence > session.latest_sequence;
            if live && let Some(stats) = run_stats {
                session.run_stats = stats;
            }
            handle_gateway_event(state, record, transcript, live);
            sync_session_title(state, session, gateway);
        }
        ServerMessage::SessionHistory {
            request_id,
            session_id: actual,
            page,
            next,
        } if &actual == session_id && state.history_request_id.as_deref() == Some(&*request_id) => {
            state.history_request_id = None;
            state.history_cursor = next;
            handle_gateway_history(state, page, Evict::Newest);
        }
        ServerMessage::SessionTranscript {
            session_id: actual,
            page,
            next,
            ..
        } if &actual == session_id => {
            state.history_cursor = next;
            handle_gateway_history(state, page, Evict::Oldest);
            sync_session_title(state, session, gateway);
        }
        ServerMessage::SessionOpened { payload, .. } if session_opened => {
            *session = payload;
            return Some(FrontendExit::Reload);
        }
        ServerMessage::Ready { payload } => {
            gateway.update(payload);
            refresh_session_info(state, session, gateway);
        }
        ServerMessage::Sessions { sessions, .. } => {
            gateway.sessions = sessions;
            sync_session_title(state, session, gateway);
            sync_tasks_centre(state, session, gateway);
        }
        ServerMessage::SessionsChanged { sessions, .. } => {
            apply_session_changes(&mut gateway.sessions, sessions);
            sync_session_title(state, session, gateway);
            sync_tasks_centre(state, session, gateway);
        }
        ServerMessage::BackgroundApprovals { approvals } => {
            gateway.background_approvals = approvals;
            state.background_approval_count = gateway.background_approvals.len();
        }
        ServerMessage::Bots { bots, .. } => {
            gateway.bots = bots;
            refresh_session_info(state, session, gateway);
        }
        ServerMessage::SessionChanged { payload } if payload.session.session_id == *session_id => {
            if payload.workspace == session.workspace
                && payload.contributions == session.contributions
            {
                if let Err(error) = refresh_session(state, session, payload, gateway) {
                    state.push(error.to_string(), TranscriptTone::Error);
                }
            } else {
                *session = payload;
                return Some(FrontendExit::Resume(session.session.session_id.share()));
            }
        }
        ServerMessage::SessionFiles {
            session_id: actual,
            files,
            ..
        } if &actual == session_id => state.open_session_files(files),
        ServerMessage::GitDiffTotals {
            request_id,
            session_id: actual,
            totals,
            ..
        } if &actual == session_id => {
            if let Some(slot) = state
                .git_diff_requests
                .remove(&*request_id)
                .and_then(|index| state.git_diff.get_mut(index))
            {
                *slot = Some(format!("+{} -{}", totals.additions, totals.deletions));
            }
        }
        ServerMessage::GitDiff {
            session_id: actual,
            scope,
            diff,
            ..
        } if &actual == session_id => {
            let title = format!("{scope:?} diff").to_ascii_lowercase();
            state.open_diff_preview(&title, &diff);
        }
        ServerMessage::Rejected { request_id, .. }
            if state.git_diff_requests.contains_key(&*request_id) =>
        {
            if let Some(slot) = state
                .git_diff_requests
                .remove(&*request_id)
                .and_then(|index| state.git_diff.get_mut(index))
            {
                *slot = None;
            }
        }
        ServerMessage::Rejected {
            request_id,
            message,
            ..
        } if state.history_request_id.as_deref() == Some(request_id.as_ref()) => {
            state.history_request_id = None;
            state.push(message, TranscriptTone::Error);
        }
        ServerMessage::Accepted { request_id }
            if state.auto_rename_request_id.as_deref() == Some(request_id.as_ref()) =>
        {
            state.auto_rename_request_id = None;
        }
        ServerMessage::Rejected { request_id, .. }
            if state.auto_rename_request_id.as_deref() == Some(request_id.as_ref()) =>
        {
            // Automatic Apple Intelligence naming fails silently and falls back to the preview.
            state.auto_rename_request_id = None;
            state.pending_ai_title = None;
            sync_session_title(state, session, gateway);
        }
        ServerMessage::Rejected {
            request_id,
            message,
            fatal,
            ..
        } if state.pending_message_drafts.contains_key(&request_id) => {
            if let Some(draft) = state.pending_message_drafts.remove(&request_id) {
                state.restore_failed_message(draft);
            }
            if state.user_turn_ids.is_empty() {
                state.optimistic_first_message = None;
                sync_session_title(state, session, gateway);
            }
            if fatal {
                state.disconnected = true;
                state.recover_unconfirmed_messages();
            }
            state.push(
                format!("message not sent: {message}"),
                TranscriptTone::Error,
            );
        }
        message => {
            if let Some(response) = render_response(&message, &gateway.provider_instances) {
                let tone = match response.severity {
                    ResponseSeverity::Neutral => TranscriptTone::Neutral,
                    ResponseSeverity::Error | ResponseSeverity::Fatal => TranscriptTone::Error,
                };
                if response.severity == ResponseSeverity::Fatal {
                    state.disconnected = true;
                    state.recover_unconfirmed_messages();
                }
                state.push(response.text, tone);
            }
        }
    }
    None
}

fn settle_message_draft(state: &mut TuiState, event: &Event) {
    let Some(id) = event.submission_id.as_deref() else {
        return;
    };
    match &event.msg {
        EventMsg::Message(message) if message.author == MessageAuthor::User => {
            state.pending_message_drafts.remove(id);
        }
        EventMsg::SubmissionRejected(_) => {
            if let Some(draft) = state.pending_message_drafts.remove(id) {
                state.restore_failed_message(draft);
            }
            if state.user_turn_ids.is_empty() {
                state.optimistic_first_message = None;
            }
        }
        _ => {}
    }
}

fn disconnect(
    state: &mut TuiState,
    uploads: &mut ClipboardUploads,
    clipboard_preparation: &mut Option<ClipboardPreparation>,
    replaying: &mut bool,
    message: impl AsRef<str>,
) {
    *replaying = false;
    if let Some(preparation) = clipboard_preparation.take() {
        drop(preparation);
    }
    uploads.abort();
    state.upload_in_progress = false;
    state.remote_file_open = None;
    if let Some(save) = state.remote_file_save.take() {
        let _kept = save.temp_dir.keep();
        state.reader.status(format!(
            "Disconnected while saving {} · local copy kept at {}",
            save.display_path,
            save.local_path.display()
        ));
    }
    state.disconnected = true;
    state.reconnect_at = Some(Instant::now() + reconnect_delay(0));
    while let Some(turn_id) = state.active_turns.pop() {
        state.finish_turn(&turn_id);
    }
    state.recover_unconfirmed_messages();
    state.push(message, TranscriptTone::Error);
}

/// Reconnects once the gateway accepts connections again, else schedules the next probe.
async fn probe_reconnect(
    gateway_endpoint: &str,
    state: &mut TuiState,
    attempt: &mut usize,
) -> Option<FrontendExit> {
    let reachable = match gateway_endpoint.parse::<mobius_gateway::client::Endpoint>() {
        Ok(endpoint) => endpoint.is_reachable(RECONNECT_PROBE_TIMEOUT).await,
        Err(_) => false,
    };
    if reachable {
        return Some(FrontendExit::Reconnect {
            draft: Some(std::mem::take(&mut state.composer.text)).filter(|draft| !draft.is_empty()),
        });
    }
    *attempt += 1;
    state.reconnect_at = Some(Instant::now() + reconnect_delay(*attempt));
    None
}

fn reconnect_delay(attempt: usize) -> Duration {
    RECONNECT_BACKOFF
        .get(attempt)
        .or(RECONNECT_BACKOFF.last())
        .copied()
        .unwrap_or(Duration::from_secs(15))
}

fn next_redraw_deadline(
    dirty: bool,
    replaying: bool,
    next_frame: &super::frames::Pacer,
    state: &TuiState,
) -> Option<Instant> {
    if replaying {
        return None;
    }
    if dirty {
        return Some(next_frame.deadline());
    }
    state.next_tail_reveal(Instant::now())
}

fn wake_redraw(dirty: &mut bool, replaying: bool, next_frame: &mut super::frames::Pacer) {
    if !*dirty {
        mark_dirty(dirty, replaying, next_frame);
    }
}

async fn sleep_until_optional(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

fn terminal_action(
    event: TerminalEvent,
    state: &mut TuiState,
    catalog: &UiCatalog,
    dirty: &mut bool,
) -> UiAction {
    match event {
        TerminalEvent::Key(key) => {
            *dirty |= matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);
            state.handle_key(key, catalog)
        }
        TerminalEvent::Paste(text) => {
            if state.capability_overlay.is_some() {
                *dirty |= state.insert_capability_overlay_paste(&text);
            } else if state.preview.is_none() && state.picker.is_none() && !state.tasks_centre.open
            {
                if let Some(editor) = state.editor.as_ref().filter(|pane| pane.focused) {
                    editor.handle_paste(&text);
                    *dirty = true;
                } else {
                    let before = (state.composer.text.len(), state.input_limit_reached);
                    state.insert_paste(&text);
                    *dirty |= before != (state.composer.text.len(), state.input_limit_reached);
                }
            }
            UiAction::None
        }
        TerminalEvent::Resize(_, _) => {
            *dirty = true;
            UiAction::None
        }
        TerminalEvent::Mouse(mouse) => {
            let (changed, action) = state.handle_mouse(mouse);
            *dirty |= changed;
            action
        }
        TerminalEvent::FocusGained | TerminalEvent::FocusLost => UiAction::None,
    }
}

fn paste_clipboard(
    state: &mut TuiState,
    uploads: &ClipboardUploads,
    clipboard_preparation: &mut Option<ClipboardPreparation>,
) {
    if state.composer_target_turn().is_some() {
        state.push(
            "files can be pasted when the agent is idle",
            TranscriptTone::Warning,
        );
        return;
    }
    if state.disconnected {
        state.push("gateway is disconnected", TranscriptTone::Error);
        return;
    }
    if state.upload_in_progress || uploads.is_active() || clipboard_preparation.is_some() {
        state.push(
            "an attachment upload is already in progress",
            TranscriptTone::Warning,
        );
        return;
    }
    match prepare_clipboard() {
        Ok(preparation) => {
            *clipboard_preparation = Some(preparation);
            state.upload_in_progress = true;
        }
        Err(error) => state.push(error, TranscriptTone::Error),
    }
}

async fn handle_clipboard_preparation(
    result: std::result::Result<
        std::result::Result<Vec<UploadCandidate>, String>,
        tokio::sync::oneshot::error::RecvError,
    >,
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
    uploads: &mut ClipboardUploads,
) {
    let candidates = match result {
        Ok(Ok(candidates)) => candidates,
        Ok(Err(error)) => {
            state.upload_in_progress = false;
            state.push(error, TranscriptTone::Error);
            return;
        }
        Err(error) => {
            state.upload_in_progress = false;
            state.push(
                format!("clipboard preparation worker stopped: {error}"),
                TranscriptTone::Error,
            );
            return;
        }
    };
    let message = match uploads.start(candidates, session_id) {
        Ok(message) => message,
        Err(error) => {
            state.upload_in_progress = false;
            state.push(error, TranscriptTone::Error);
            return;
        }
    };
    if let Err(error) = sender.send(message).await {
        uploads.abort();
        state.upload_in_progress = false;
        state.push(error.to_string(), TranscriptTone::Error);
    }
}

async fn interrupt_active_turn(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    if let Some(turn_id) = state.active_turn().map(Arc::clone)
        && let Err(error) = send_op(sender, session_id, Op::Interrupt { turn_id }).await
    {
        state.push(
            format!("could not interrupt the active turn: {error}"),
            TranscriptTone::Error,
        );
    }
}

async fn send_and_report(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    op: Op,
    state: &mut TuiState,
    draft: Option<InputDraft>,
) {
    let requests_preview = matches!(op, Op::CapabilityCommand { .. });
    let is_message = matches!(op, Op::Message { .. });
    if let Op::Message { message } = &op {
        state.note_submitted_first_message(&message.text);
    }
    if requests_preview {
        state.preview_request_id = None;
    }
    match send_op(sender, session_id, op).await {
        Ok(id) if requests_preview => state.preview_request_id = Some(id),
        Ok(id) if is_message => {
            if let Some(draft) = draft {
                state.pending_message_drafts.insert(id, draft);
            }
        }
        Ok(_) => {}
        Err(error) => {
            if is_message && state.user_turn_ids.is_empty() {
                state.optimistic_first_message = None;
            }
            if let Some(draft) = draft.filter(|_| is_message) {
                state.restore_failed_message(draft);
            }
            state.push(error.to_string(), TranscriptTone::Error);
        }
    }
}

async fn send_gateway_action(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    action: GatewayAction,
    state: &mut TuiState,
) {
    let request_id: Arc<str> = crate::fresh_id();
    let deletes_current = matches!(action, GatewayAction::DeleteCurrent);
    match sender
        .send(prepare(action, session_id, Arc::clone(&request_id)))
        .await
    {
        Ok(()) if deletes_current => state.deletion_request_id = Some(request_id),
        Ok(()) => {}
        Err(error) => state.push(error.to_string(), TranscriptTone::Error),
    }
}

async fn request_earlier_history(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    let Some(cursor) = &state.history_cursor else {
        return;
    };
    let before = HistoryCursor {
        session_id: cursor.session_id.share(),
        before_sequence: cursor.before_sequence,
    };
    let request_id: Arc<str> = crate::fresh_id();
    match sender
        .send(ClientMessage::GetSessionHistory {
            request_id: Arc::clone(&request_id),
            session_id: session_id.share(),
            before: Some(before),
        })
        .await
    {
        Ok(()) => state.history_request_id = Some(request_id),
        Err(error) => state.push(error.to_string(), TranscriptTone::Error),
    }
}

async fn start_file_download(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    file: SessionFileReference,
    state: &mut TuiState,
) {
    if state.file_download.is_some() {
        state.push(
            "wait for the current file download to finish",
            TranscriptTone::Warning,
        );
        return;
    }
    let directory = match std::env::current_dir() {
        Ok(directory) => directory,
        Err(error) => {
            state.push(error.to_string(), TranscriptTone::Error);
            return;
        }
    };
    let (output, staged) = match NamedTempFile::new_in(&directory) {
        Ok(staged) => staged.into_parts(),
        Err(error) => {
            state.push(error.to_string(), TranscriptTone::Error);
            return;
        }
    };
    let request_id: Arc<str> = crate::fresh_id();
    let request = ClientMessage::ReadSessionFile {
        request_id: Arc::clone(&request_id),
        session_id: session_id.share(),
        file_id: file.id.clone(), // rules-allow: the wire message and the pending download each own the file id
        offset: 0,
        max_bytes: mobius_gateway::wire::MAX_READ_CHUNK_BYTES,
    };
    if let Err(error) = sender.send(request).await {
        state.push(error.to_string(), TranscriptTone::Error);
        return;
    }
    state.file_download = Some(super::PendingFileDownload {
        request_id,
        session_id: session_id.share(),
        file,
        directory,
        output: tokio::fs::File::from_std(output),
        staged,
        preview: Vec::new(),
        preview_truncated: false,
    });
}

/// Moves a finished download to the first free numbered name, never replacing a file.
fn publish_download(
    mut staged: TempPath,
    directory: &Path,
    requested_name: &str,
) -> io::Result<PathBuf> {
    let requested = Path::new(requested_name)
        .file_name()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| std::ffi::OsStr::new("download"));
    let path = Path::new(requested);
    let stem = path.file_stem().unwrap_or(requested).to_string_lossy();
    let extension = path.extension().map(|value| value.to_string_lossy());
    for suffix in 0_u32..=u32::MAX {
        let name = if suffix == 0 {
            requested.to_os_string()
        } else if let Some(extension) = &extension {
            format!("{stem}-{suffix}.{extension}").into()
        } else {
            format!("{stem}-{suffix}").into()
        };
        let destination = directory.join(name);
        match staged.persist_noclobber(&destination) {
            Ok(()) => return Ok(destination),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                staged = error.path;
            }
            Err(error) => return Err(error.error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no available download filename",
    ))
}

async fn handle_file_download_message(
    message: &ServerMessage,
    sender: &GatewaySender,
    state: &mut TuiState,
) -> bool {
    let Some(download) = state.file_download.as_ref() else {
        return false;
    };
    let matches_request = match message {
        ServerMessage::SessionFileChunk { request_id, .. } => *request_id == download.request_id,
        ServerMessage::Rejected { request_id, .. } => **request_id == *download.request_id,
        _ => false,
    };
    if !matches_request {
        return false;
    }
    match message {
        ServerMessage::Rejected { message, .. } => {
            fail_file_download(state, message);
        }
        ServerMessage::SessionFileChunk {
            data, next_offset, ..
        } => {
            if let Err(error) = write_file_chunk(state, data).await {
                fail_file_download(state, &error.to_string());
                return true;
            }
            if let Some(offset) = next_offset {
                let request_id: Arc<str> = crate::fresh_id();
                let Some(download) = state.file_download.as_mut() else {
                    return true;
                };
                download.request_id.clone_from(&request_id);
                let request = ClientMessage::ReadSessionFile {
                    request_id,
                    session_id: download.session_id.share(),
                    file_id: download.file.id.clone(), // rules-allow: the wire message and the pending download each own the file id
                    offset: *offset,
                    max_bytes: mobius_gateway::wire::MAX_READ_CHUNK_BYTES,
                };
                if let Err(error) = sender.send(request).await {
                    fail_file_download(state, &error.to_string());
                }
            } else {
                finish_file_download(state).await;
            }
        }
        _ => unreachable!("matched file response"),
    }
    true
}

async fn write_file_chunk(state: &mut TuiState, data: &[u8]) -> io::Result<()> {
    let download = state.file_download.as_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "session file download is not active",
        )
    })?;
    download.output.write_all(data).await?;
    let available = super::MAX_ENTRY_BYTES.saturating_sub(download.preview.len());
    download.preview.extend(data.iter().take(available));
    download.preview_truncated |= data.len() > available;
    Ok(())
}

async fn finish_file_download(state: &mut TuiState) {
    let Some(mut download) = state.file_download.take() else {
        return;
    };
    if let Err(error) = download.output.flush().await {
        state.push(error.to_string(), TranscriptTone::Error);
        return;
    }
    drop(download.output);
    match publish_download(download.staged, &download.directory, &download.file.name) {
        Ok(destination) => state.push(
            format!("saved {}", destination.display()),
            TranscriptTone::Success,
        ),
        Err(error) => {
            state.push(error.to_string(), TranscriptTone::Error);
            return;
        }
    }
    if let Ok(mut text) = String::from_utf8(download.preview) {
        if download.preview_truncated {
            text.push_str("\n\n[preview truncated]");
        }
        state.push_titled(&download.file.name, &text, TranscriptTone::Neutral);
    }
}

fn fail_file_download(state: &mut TuiState, message: &str) {
    state.file_download = None;
    state.push(message, TranscriptTone::Error);
}

async fn open_transcript_link(
    href: &str,
    terminal: &ChatTerminal,
    sender: &GatewaySender,
    session: &SessionReadyPayload,
    gateway_endpoint: &str,
    state: &mut TuiState,
) {
    let Some(target) = links::parse(href) else {
        state.reader.status("Unsupported or unsafe link".into());
        return;
    };
    match target {
        LinkTarget::Browser(url) => match links::open_browser(&url) {
            Ok(()) => state.reader.status(format!("Opened {url}")),
            Err(error) => state.reader.status(error),
        },
        LinkTarget::File(file_target) => {
            let local = links::is_local_gateway(gateway_endpoint);
            let workspace = session.workspace.as_ref().map(|ws| ws.path.as_path());
            match links::route_file(file_target, workspace, local) {
                FileOpenRoute::Unavailable(message) => state.reader.status(message),
                FileOpenRoute::Local {
                    path,
                    display_name,
                    display_path,
                    line,
                    column,
                } => {
                    close_open_editor(sender, &session.session.session_id, state).await;
                    let request = OpenEditorRequest {
                        source: EditorSource::Local {
                            file_path: path,
                            working_dir: workspace.map(Path::to_path_buf),
                            subtitle: display_path,
                        },
                        title: display_name,
                        line,
                        column,
                        initial_size: initial_editor_size(terminal.dimensions()),
                    };
                    open_editor_pane(request, state);
                }
                FileOpenRoute::Remote(target) => {
                    if state.disconnected {
                        state
                            .reader
                            .status("Gateway is disconnected · cannot load remote file".into());
                        return;
                    }
                    start_remote_file_open(sender, &session.session.session_id, target, state)
                        .await;
                }
            }
        }
    }
}

fn open_editor_pane(request: OpenEditorRequest, state: &mut TuiState) {
    match EditorPane::spawn(request) {
        Ok(pane) => {
            state.tasks_centre.close();
            state.picker = None;
            state.preview = None;
            state.capability_overlay = None;
            state.editor = Some(pane);
            state.reader.clear_status();
        }
        Err(error) => {
            state.reader.status(error);
        }
    }
}

async fn close_open_editor(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    if let Some(pane) = state.editor.take() {
        let closed = pane.close_now();
        finalize_closed_editor(closed, sender, session_id, state).await;
    }
}

async fn handle_editor_event(
    event: Option<EditorEvent>,
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    match event {
        Some(EditorEvent::Output(bytes)) => {
            let exited = if let Some(pane) = state.editor.as_mut() {
                pane.process_output(&bytes);
                pane.drain_queued_output()
            } else {
                None
            };
            if let Some(exit) = exited
                && let Some(pane) = state.editor.take()
            {
                let closed = pane.finish_exit(exit);
                finalize_closed_editor(closed, sender, session_id, state).await;
            }
        }
        Some(EditorEvent::Exited(exit)) => {
            if let Some(pane) = state.editor.take() {
                let closed = pane.finish_exit(exit);
                finalize_closed_editor(closed, sender, session_id, state).await;
            }
        }
        None => {
            close_open_editor(sender, session_id, state).await;
        }
    }
}

async fn finalize_closed_editor(
    closed: ClosedEditor,
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
) {
    if let Some(failure) = closed.failure {
        if let Some(backing) = closed.remote {
            sync_remote_backing(backing, sender, session_id, state, false).await;
        }
        state.reader.status(failure);
        return;
    }
    if let Some(backing) = closed.remote {
        sync_remote_backing(backing, sender, session_id, state, closed.quick_clean_exit).await;
        return;
    }
    if closed.quick_clean_exit {
        state
            .reader
            .status(format!("Opened {} in {}", closed.title, closed.editor_name));
    } else {
        state.reader.clear_status();
    }
}

enum RemoteWritePlan {
    Unchanged {
        notice: Option<String>,
    },
    Write {
        path: String,
        content: String,
        display_path: String,
        local_path: PathBuf,
        temp_dir: tempfile::TempDir,
    },
    KeptLocal(String),
}

async fn prepare_remote_write(
    backing: RemoteFileBacking,
    quick_clean_exit: bool,
) -> RemoteWritePlan {
    let current_bytes = match tokio::fs::read(&backing.local_path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return RemoteWritePlan::KeptLocal(format!(
                "Could not read edited {}: {error}",
                backing.display_path
            ));
        }
    };
    if current_bytes == backing.original_bytes {
        let notice = quick_clean_exit.then(|| {
            format!(
                "Opened {} (use a blocking flag like --wait to sync remote edits)",
                backing.display_path
            )
        });
        return RemoteWritePlan::Unchanged { notice };
    }
    let Some(write_path) = backing.write_path else {
        let _kept = backing.temp_dir.keep();
        return RemoteWritePlan::KeptLocal(format!(
            "Edits to {} cannot sync outside workspace · copy kept at {}",
            backing.display_path,
            backing.local_path.display()
        ));
    };
    if current_bytes.len() > MAX_REMOTE_WRITE_BYTES {
        let _kept = backing.temp_dir.keep();
        return RemoteWritePlan::KeptLocal(format!(
            "{} exceeds the 1 MiB remote write limit · copy kept at {}",
            backing.display_path,
            backing.local_path.display()
        ));
    }
    let Ok(content) = String::from_utf8(current_bytes) else {
        let _kept = backing.temp_dir.keep();
        return RemoteWritePlan::KeptLocal(format!(
            "Non-UTF-8 edits to {} cannot sync · copy kept at {}",
            backing.display_path,
            backing.local_path.display()
        ));
    };
    RemoteWritePlan::Write {
        path: write_path,
        content,
        display_path: backing.display_path,
        local_path: backing.local_path,
        temp_dir: backing.temp_dir,
    }
}

async fn sync_remote_backing(
    backing: RemoteFileBacking,
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    state: &mut TuiState,
    quick_clean_exit: bool,
) {
    match prepare_remote_write(backing, quick_clean_exit).await {
        RemoteWritePlan::Unchanged { notice: None } => {
            state.reader.clear_status();
        }
        RemoteWritePlan::Unchanged {
            notice: Some(notice),
        }
        | RemoteWritePlan::KeptLocal(notice) => state.reader.status(notice),
        RemoteWritePlan::Write {
            path,
            content,
            display_path,
            local_path,
            temp_dir,
        } => {
            let request_id: Arc<str> = crate::fresh_id();
            let message = ClientMessage::WriteWorkspaceFile {
                request_id: Arc::clone(&request_id),
                session_id: session_id.share(),
                path,
                content,
            };
            if let Err(error) = sender.send(message).await {
                let _kept = temp_dir.keep();
                state.reader.status(format!(
                    "Could not save {display_path}: {error} · copy kept at {}",
                    local_path.display()
                ));
                return;
            }
            state
                .reader
                .status(format!("Saving {display_path} to remote workspace…"));
            state.remote_file_save = Some(PendingRemoteFileSave {
                request_id,
                display_path,
                local_path,
                temp_dir,
            });
        }
    }
}

async fn start_remote_file_open(
    sender: &GatewaySender,
    session_id: &mobius::SessionId,
    target: RemoteFileTarget,
    state: &mut TuiState,
) {
    let request_id: Arc<str> = crate::fresh_id();
    let request = ClientMessage::ReadWorkspaceFile {
        request_id: Arc::clone(&request_id),
        session_id: session_id.share(),
        path: target.gateway_path.clone(), // rules-allow: wire request and pending state both need the gateway path for subsequent chunks
        offset: 0,
        max_bytes: mobius_gateway::wire::MAX_READ_CHUNK_BYTES,
    };
    if let Err(error) = sender.send(request).await {
        state
            .reader
            .status(format!("Could not load {}: {error}", target.display_path));
        return;
    }
    state
        .reader
        .status(format!("Loading {}…", target.display_path));
    state.remote_file_open = Some(PendingRemoteFileOpen {
        request_id,
        session_id: session_id.share(),
        target,
        bytes: Vec::new(),
    });
}

fn settle_remote_file_save(message: &ServerMessage, state: &mut TuiState) -> bool {
    let Some(save) = state.remote_file_save.as_ref() else {
        return false;
    };
    let matches_save = match message {
        ServerMessage::Accepted { request_id } => *request_id == save.request_id,
        ServerMessage::Rejected { request_id, .. } => **request_id == *save.request_id,
        _ => false,
    };
    if !matches_save {
        return false;
    }
    let Some(save) = state.remote_file_save.take() else {
        return true;
    };
    match message {
        ServerMessage::Accepted { .. } => {
            state
                .reader
                .status(format!("Saved {} to remote workspace", save.display_path));
        }
        ServerMessage::Rejected { message, .. } => {
            let _kept = save.temp_dir.keep();
            state.reader.status(format!(
                "Could not save {}: {message} · copy kept at {}",
                save.display_path,
                save.local_path.display()
            ));
        }
        _ => {}
    }
    true
}

async fn handle_remote_file_message(
    message: &ServerMessage,
    sender: &GatewaySender,
    terminal_size: (u16, u16),
    state: &mut TuiState,
) -> bool {
    if settle_remote_file_save(message, state) {
        return true;
    }

    let Some(pending) = state.remote_file_open.as_ref() else {
        return false;
    };
    let matches_open = match message {
        ServerMessage::WorkspaceFileChunk { request_id, .. } => *request_id == pending.request_id,
        ServerMessage::Rejected { request_id, .. } => **request_id == *pending.request_id,
        _ => false,
    };
    if !matches_open {
        return false;
    }
    match message {
        ServerMessage::Rejected { message, .. } => {
            let display_path = state
                .remote_file_open
                .take()
                .map_or_else(|| "file".to_owned(), |pending| pending.target.display_path);
            state
                .reader
                .status(format!("Could not open {display_path}: {message}"));
        }
        ServerMessage::WorkspaceFileChunk {
            data, next_offset, ..
        } => {
            let Some(pending) = state.remote_file_open.as_mut() else {
                return true;
            };
            if pending.bytes.len().saturating_add(data.len()) > MAX_REMOTE_EDITOR_BYTES {
                let display_path = state
                    .remote_file_open
                    .take()
                    .map_or_else(|| "file".to_owned(), |pending| pending.target.display_path);
                state
                    .reader
                    .status(format!("{display_path} exceeds the 16 MiB editor limit"));
                return true;
            }
            pending.bytes.extend_from_slice(data);
            if let Some(offset) = next_offset {
                let request_id: Arc<str> = crate::fresh_id();
                pending.request_id = Arc::clone(&request_id);
                let request = ClientMessage::ReadWorkspaceFile {
                    request_id,
                    session_id: pending.session_id.share(),
                    path: pending.target.gateway_path.clone(), // rules-allow: each chunk request names the file being fetched
                    offset: *offset,
                    max_bytes: mobius_gateway::wire::MAX_READ_CHUNK_BYTES,
                };
                if let Err(error) = sender.send(request).await {
                    let display_path = state
                        .remote_file_open
                        .take()
                        .map_or_else(|| "file".to_owned(), |pending| pending.target.display_path);
                    state
                        .reader
                        .status(format!("Could not load {display_path}: {error}"));
                }
            } else if let Some(pending) = state.remote_file_open.take() {
                finish_remote_file_open(pending, sender, terminal_size, state).await;
            }
        }
        _ => {}
    }
    true
}

async fn finish_remote_file_open(
    pending: PendingRemoteFileOpen,
    sender: &GatewaySender,
    terminal_size: (u16, u16),
    state: &mut TuiState,
) {
    let temp_dir = match tempfile::Builder::new().prefix("mobius-edit-").tempdir() {
        Ok(dir) => dir,
        Err(error) => {
            state.reader.status(format!(
                "Could not stage {}: {error}",
                pending.target.display_path
            ));
            return;
        }
    };
    let safe_name = Path::new(&pending.target.display_name)
        .file_name()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| std::ffi::OsStr::new("file"));
    let local_path = temp_dir.path().join(safe_name);
    if let Err(error) = write_private_file(&local_path, &pending.bytes).await {
        state.reader.status(format!(
            "Could not stage {}: {error}",
            pending.target.display_path
        ));
        return;
    }
    close_open_editor(sender, &pending.session_id, state).await;
    let backing = RemoteFileBacking {
        temp_dir,
        local_path,
        original_bytes: pending.bytes,
        write_path: pending.target.write_path,
        display_path: pending.target.display_path,
    };
    let request = OpenEditorRequest {
        source: EditorSource::Remote(backing),
        title: pending.target.display_name,
        line: pending.target.line,
        column: pending.target.column,
        initial_size: initial_editor_size(terminal_size),
    };
    open_editor_pane(request, state);
}

async fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(bytes).await?;
    file.flush().await
}

async fn open_gateway_settings(
    terminal: &mut Screen,
    gateway_endpoint: &str,
    state: &mut TuiState,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
) -> bool {
    match gateway::run(terminal, gateway_endpoint, sender, events, gateway).await {
        Ok(reconnect) => reconnect,
        Err(error) => {
            state.push(error.to_string(), TranscriptTone::Error);
            false
        }
    }
}

async fn open_extensions(
    terminal: &mut Screen,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    session: &SessionReadyPayload,
    state: &mut TuiState,
) {
    let result = extensions::run(terminal, sender, events, gateway).await;
    refresh_session_info(state, session, gateway);
    if let Err(error) = result {
        state.push(error.to_string(), TranscriptTone::Error);
    }
}

async fn open_resume_picker(
    terminal: &mut Screen,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    session: &SessionReadyPayload,
    state: &mut TuiState,
) -> Option<FrontendExit> {
    let current_session_id = session.session.session_id.share();
    let context = resume::ResumeContext {
        current_session_id: Some(current_session_id.share()),
        current_workspace_id: session.workspace.as_ref().map(|workspace| {
            workspace.id.clone() // rules-allow: ResumeContext owns the workspace ID while the session keeps its workspace
        }),
        current_cwd: session
            .workspace
            .as_ref()
            .map(|workspace| workspace.path.display().to_string()),
    };
    let result = resume::run(terminal, sender, events, gateway, context).await;
    if !gateway
        .sessions
        .iter()
        .any(|candidate| candidate.session_id == current_session_id)
    {
        return Some(FrontendExit::Fresh);
    }
    refresh_session_info(state, session, gateway);
    match result {
        Ok(Some(chosen)) if chosen != current_session_id => {
            return Some(FrontendExit::Resume(chosen));
        }
        Ok(_) => {}
        Err(error) => state.push(error.to_string(), TranscriptTone::Error),
    }
    None
}

async fn open_bots(
    terminal: &mut Screen,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    session: &SessionReadyPayload,
    state: &mut TuiState,
) -> Option<FrontendExit> {
    let session_id = &session.session.session_id;
    let bot_id = &session.session.context.owner_id;
    let result = bots::run(
        terminal,
        sender,
        events,
        gateway,
        Some(bot_id),
        Some(bot_id),
    )
    .await;
    if !gateway
        .sessions
        .iter()
        .any(|candidate| candidate.session_id == *session_id)
    {
        return Some(FrontendExit::Fresh);
    }
    refresh_session_info(state, session, gateway);
    match result {
        Ok(Some(session_id)) => return Some(FrontendExit::Resume(session_id)),
        Ok(None) => {}
        Err(error) => state.push(error.to_string(), TranscriptTone::Error),
    }
    None
}

fn refresh_session(
    state: &mut TuiState,
    session: &mut SessionReadyPayload,
    mut payload: SessionReadyPayload,
    gateway: &ReadyPayload,
) -> Result<()> {
    sync_session(state, &mut payload, gateway)?;
    *session = payload;
    Ok(())
}

/// Moves the session's pending approvals into the TUI, which owns them from here on.
fn sync_session(
    state: &mut TuiState,
    session: &mut SessionReadyPayload,
    gateway: &ReadyPayload,
) -> Result<()> {
    sync_session_info(state, session, gateway)?;
    sync_background_jobs(state, session);
    state.active_turns.clone_from(&session.active_turn_ids);
    state.approvals.clear();
    state.restore_draft();
    state.turn_started_at = (!state.active_turns.is_empty()).then(Instant::now);
    // A fresh open replays no token counts; the payload carries the latest one.
    if let Some(info) = &session.token_usage {
        state.usage = super::events::usage_status(info, state.context_limit);
    }
    for request in std::mem::take(&mut session.pending_approvals) {
        state.begin_approval(request);
    }
    Ok(())
}

/// The gateway snapshots command widgets; it never replays their past running states.
fn sync_background_jobs(state: &mut TuiState, session: &SessionReadyPayload) {
    let current = session
        .widgets
        .iter()
        .find(|widget| is_background_jobs(&widget.capability, &widget.item));
    let update = if let Some(widget) = current {
        FrontendEvent::Widget {
            capability: Arc::clone(&widget.capability),
            item: Arc::clone(&widget.item),
        }
    } else if let Some((owner, widget)) = state
        .widgets
        .iter()
        .find(|(owner, widget)| is_background_jobs(owner, widget))
    {
        FrontendEvent::RemoveWidget {
            capability: Arc::clone(owner),
            id: widget.id.to_string(),
        }
    } else {
        return;
    };
    crate::frontend::dashboard::apply_widget_event(
        update,
        Some(&mut state.widgets),
        state.capability_overlay.as_mut(),
    );
}

fn refresh_session_info(
    state: &mut TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) {
    if let Err(error) = sync_session_info(state, session, gateway) {
        state.push(error.to_string(), TranscriptTone::Error);
    }
}

fn sync_session_info(
    state: &mut TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) -> Result<()> {
    let bot = session_bot(gateway, session)?;
    state.model.model = super::terminal_text(&session.session.model.model).into();
    state.model.reasoning_effort = session
        .session
        .model
        .reasoning_effort
        .as_deref()
        .map(|effort| super::terminal_text(effort).into());
    state.model_route = Arc::clone(&session.session.model.route);
    state.agent_summary = agent_summary(gateway, session, bot);
    state.active_message_delivery = Some(session.active_message_delivery);
    state.context_limit = session.context_limit_tokens;
    state.usage.apply_context_limit(state.context_limit);
    state.background_approval_count = gateway.background_approvals.len();
    sync_session_title(state, session, gateway);
    sync_tasks_centre(state, session, gateway);
    Ok(())
}

fn conversation_bot<'a>(
    gateway: &'a ReadyPayload,
    session_id: &mobius::SessionId,
) -> Option<&'a BotRecord> {
    gateway
        .bots
        .iter()
        .find(|bot| bot.conversation_session_id == *session_id)
}

fn bot_display_title(bot: &BotRecord) -> String {
    apple_titles::clean_session_title(&bot.name)
        .unwrap_or_else(|| format!("@{}", super::terminal_text(&bot.handle)))
}

fn session_record<'a>(
    gateway: &'a ReadyPayload,
    session_id: &mobius::SessionId,
) -> Option<&'a SessionRecord> {
    gateway
        .sessions
        .iter()
        .find(|candidate| candidate.session_id == *session_id)
}

fn resolve_session_tab_title(
    state: &TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) -> String {
    let session_id = &session.session.session_id;
    if let Some(bot) = conversation_bot(gateway, session_id) {
        return bot_display_title(bot);
    }
    let record = session_record(gateway, session_id);
    if record.is_some_and(|item| item.kind == SessionKind::Persistent)
        && let Ok(bot) = session_bot(gateway, session)
    {
        return bot_display_title(bot);
    }
    if let Some(title) = record
        .and_then(|item| item.title.as_deref())
        .and_then(apple_titles::clean_session_title)
    {
        return title;
    }
    if let Some(title) = state
        .pending_ai_title
        .as_deref()
        .and_then(apple_titles::clean_session_title)
    {
        return title;
    }
    if let Some(preview) = record
        .and_then(|item| item.first_user_message.as_deref())
        .or(state.first_user_message.as_deref())
        .or(state.optimistic_first_message.as_deref())
        .and_then(apple_titles::first_message_preview)
    {
        return preview;
    }
    "New chat".into()
}

fn sync_session_title(state: &mut TuiState, session: &SessionReadyPayload, gateway: &ReadyPayload) {
    if session_record(gateway, &session.session.session_id)
        .and_then(|item| item.title.as_deref())
        .is_some_and(|title| !title.trim().is_empty())
    {
        state.pending_ai_title = None;
    }
    state.tab_title = resolve_session_tab_title(state, session, gateway);
}

fn can_auto_title_session(session: &SessionReadyPayload, gateway: &ReadyPayload) -> bool {
    let session_id = &session.session.session_id;
    if conversation_bot(gateway, session_id).is_some() {
        return false;
    }
    session_record(gateway, session_id).is_none_or(|record| {
        record.kind != SessionKind::Persistent
            && record
                .title
                .as_deref()
                .is_none_or(|title| title.trim().is_empty())
    })
}

fn maybe_prewarm_title(
    state: &mut TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) {
    if state.title_prewarmed
        || state.title_naming_attempted
        || state.composer.text.trim().is_empty()
        || !can_auto_title_session(session, gateway)
    {
        return;
    }
    let has_message = state.first_user_message.is_some()
        || session_record(gateway, &session.session.session_id)
            .and_then(|record| record.first_user_message.as_deref())
            .is_some_and(|message| !message.trim().is_empty());
    if has_message {
        return;
    }
    state.title_prewarmed = true;
    apple_titles::prewarm(session.session.session_id.as_str());
}

fn auto_title_input<'a>(
    state: &'a TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) -> Option<(&'a str, String)> {
    if state.title_naming_attempted
        || state.disconnected
        || state.history_cursor.is_some()
        || state.user_turn_count() != 1
        || !can_auto_title_session(session, gateway)
    {
        return None;
    }
    let message = state
        .first_user_message
        .as_deref()
        .filter(|text| !text.trim().is_empty())?;
    Some((message, state.first_reply()))
}

fn poll_auto_title(
    pending: &mut Option<tokio::sync::oneshot::Receiver<Option<String>>>,
    state: &mut TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) {
    if pending.is_none()
        && let Some(receiver) = maybe_start_auto_title(state, session, gateway)
    {
        *pending = Some(receiver);
    }
}

fn maybe_start_auto_title(
    state: &mut TuiState,
    session: &SessionReadyPayload,
    gateway: &ReadyPayload,
) -> Option<tokio::sync::oneshot::Receiver<Option<String>>> {
    if !std::mem::take(&mut state.pending_title_trigger) {
        return None;
    }
    let (message, reply) = auto_title_input(state, session, gateway)?;
    let receiver = apple_titles::generate(message, &reply);
    state.title_naming_attempted = true;
    receiver
}

async fn apply_generated_title(
    result: std::result::Result<Option<String>, tokio::sync::oneshot::error::RecvError>,
    sender: &GatewaySender,
    gateway: &ReadyPayload,
    session: &SessionReadyPayload,
    state: &mut TuiState,
) {
    let Ok(Some(raw_title)) = result else {
        return;
    };
    let Some(title) = apple_titles::clean_session_title(&raw_title) else {
        return;
    };
    if state.disconnected || !can_auto_title_session(session, gateway) {
        return;
    }
    let request_id: Arc<str> = crate::fresh_id();
    let pending_title = title.as_str().to_owned();
    let message = ClientMessage::RenameSession {
        request_id: Arc::clone(&request_id),
        session_id: session.session.session_id.share(),
        title,
    };
    if sender.send(message).await.is_ok() {
        state.auto_rename_request_id = Some(request_id);
        state.pending_ai_title = Some(pending_title);
        sync_session_title(state, session, gateway);
    }
}

fn sync_tasks_centre(state: &mut TuiState, session: &SessionReadyPayload, gateway: &ReadyPayload) {
    state.tasks_centre.sync(
        &gateway.sessions,
        &gateway.bots,
        Some(&session.session.session_id),
        session
            .workspace
            .as_ref()
            .map(|workspace| workspace.id.as_str()),
    );
}

fn enrich_resume_picker(
    event: &mut EventMsg,
    sessions: &[SessionRecord],
    bots: &[BotRecord],
    current_workspace_id: Option<&str>,
) {
    let EventMsg::Frontend(FrontendEvent::Picker { options, .. }) = event else {
        return;
    };
    for option in options {
        let Op::ResumeSession { session_id } = &option.op else {
            continue;
        };
        let Some(session) = sessions
            .iter()
            .find(|session| session.session_id == *session_id)
        else {
            continue;
        };
        if let Some(title) = &session.title {
            option.label.clone_from(title);
        }
        let mut details: Vec<std::borrow::Cow<'_, str>> = vec![
            format!(
                "{}{}",
                session_status(session),
                crate::frontend::terminal::chat_indicators(&session.activity)
            )
            .into(),
        ];
        details.push(
            if current_workspace_id.is_some()
                && session.session_context.workspace_id.as_deref() == current_workspace_id
            {
                "this workspace"
            } else {
                session
                    .session_context
                    .workspace_label
                    .as_deref()
                    .unwrap_or("Bot conversation")
            }
            .into(),
        );
        if let Some(origin) = &session.session_context.origin_label {
            details.push(origin.as_str().into());
        }
        if let Some(handle) = bot_handle(&session.session_context.owner_id, bots) {
            details.push(format!("@{handle}").into());
        }
        details.push(format!("started {}", human_time(session.created_at)).into());
        option.description = details.join(" · ");
    }
}

fn session_status(session: &SessionRecord) -> &'static str {
    match session.activity.state {
        SessionActivityState::Running => "running",
        SessionActivityState::AwaitingApproval => "awaiting approval",
        SessionActivityState::Idle => match session.activity.last_outcome {
            Some(ExecutionOutcome::Completed) => "done",
            Some(ExecutionOutcome::Aborted) => "aborted",
            Some(ExecutionOutcome::Failed) => "failed",
            None if session.execution_stats.run_count == 0 => "new",
            None => "idle",
        },
    }
}

fn bot_handle<'a>(bot_id: &str, bots: &'a [BotRecord]) -> Option<&'a str> {
    bots.iter()
        .find(|bot| *bot.id == *bot_id)
        .map(|bot| &*bot.handle)
}

fn session_bot<'a>(
    gateway: &'a ReadyPayload,
    session: &SessionReadyPayload,
) -> Result<&'a BotRecord> {
    gateway
        .bots
        .iter()
        .find(|bot| bot.id == session.session.context.owner_id)
        .ok_or_else(|| {
            Error::Internal(format!(
                "session {} references unknown Bot {}",
                session.session.session_id, session.session.context.owner_id
            ))
        })
}

fn human_time(timestamp_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(timestamp_ms).map_or_else(
        || "unknown time".into(),
        |time| {
            time.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string()
        },
    )
}

fn agent_summary(gateway: &ReadyPayload, session: &SessionReadyPayload, bot: &BotRecord) -> String {
    let bot_label = format!("@{}", bot.handle);
    let providers = gateway
        .provider_instances
        .iter()
        .filter(|entry| entry.configured)
        .map(|entry| entry.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let middleware = gateway
        .agent_catalog
        .middleware_features
        .iter()
        .filter(|feature| {
            feature.required
                || bot
                    .config
                    .config
                    .mobius()
                    .is_some_and(|composition| composition.middleware.enabled(&feature.id))
        })
        .map(|feature| feature.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let counts = session
        .contributions
        .iter()
        .filter_map(|contribution| {
            contribution.count.map(|count| {
                let label = gateway
                    .agent_catalog
                    .middleware_features
                    .iter()
                    .find(|feature| *feature.id == *contribution.capability)
                    .map_or(&*contribution.capability, |feature| feature.label.as_str());
                format!("{label}: {count}")
            })
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let reasoning = session
        .session
        .model
        .reasoning_effort
        .as_deref()
        .unwrap_or("default");
    format!(
        "MÖBIUS v{} · {bot_label}\nmodel: {} · {reasoning}\nproviders: {}\ncapabilities: {}\n{}workspace: {}",
        env!("CARGO_PKG_VERSION"),
        super::terminal_text(&session.session.model.model),
        if providers.is_empty() {
            "none"
        } else {
            &providers
        },
        if middleware.is_empty() {
            "none"
        } else {
            &middleware
        },
        if counts.is_empty() {
            String::new()
        } else {
            format!("{counts}\n")
        },
        session.workspace.as_ref().map_or_else(
            || "Bot conversation".into(),
            |workspace| super::terminal_text(&workspace.path.display().to_string())
        ),
    )
}

async fn send_op(
    sender: &mobius_gateway::client::GatewaySender,
    session_id: &mobius::SessionId,
    op: Op,
) -> Result<Arc<str>> {
    let id: Arc<str> = crate::fresh_id();
    crate::frontend::submit(sender, session_id, Arc::clone(&id), op).await?;
    Ok(id)
}

#[cfg(test)]
mod tests;
