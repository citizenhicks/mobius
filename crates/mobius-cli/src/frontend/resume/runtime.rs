use std::path::PathBuf;
use std::sync::Arc;

use mobius::Result;
use mobius::backend::session_files::SessionFileSelection;
use mobius_gateway::client::{GatewayEvents, GatewaySender};
use mobius_gateway::wire::{
    ClientMessage, ReadyPayload, ServerFrame, ServerMessage, apply_session_changes,
};
use ratatui::crossterm::event::Event;

use super::state::{PreviewEntry, ResumeAction, ResumeContext, ResumeState};
use super::view::render;
use crate::frontend::response::ScreenEvents;
use crate::frontend::terminal::{Screen, TerminalGuard, next_input_batch, redraw_screen};
use crate::frontend::theme::Role;
use crate::gateway_error;

/// Runs the Resume session picker inside an existing terminal screen (e.g. from `/resume`).
pub(in crate::frontend) async fn run(
    terminal: &mut Screen,
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    context: ResumeContext,
) -> Result<Option<mobius::SessionId>> {
    redraw_screen(terminal)?;
    let mut state = ResumeState::new(context, gateway);
    let mut events = ScreenEvents::new(events);
    let mut dirty = true;

    let refresh_id: Arc<str> = crate::fresh_id();
    let mut refresh_request = if let Err(error) = sender
        .send(ClientMessage::ListSessions {
            request_id: Arc::clone(&refresh_id),
        })
        .await
    {
        state.notice = Some((error.to_string(), Role::Error));
        None
    } else {
        Some(refresh_id)
    };

    'screen: loop {
        maybe_request_preview(sender, &mut state, gateway).await;
        if dirty {
            terminal.draw(|frame| render(frame, &mut state, gateway))?;
            dirty = false;
        }
        tokio::select! {
            frame = events.next() => {
                if let Some(frame) = frame? {
                    if let Some(deferred) =
                        handle_frame(frame.message, gateway, &mut state, &mut refresh_request)
                    {
                        events.frames.defer(deferred).map_err(gateway_error)?;
                    }
                } else {
                    state.notice = Some(("Gateway disconnected · Esc exits".into(), Role::Error));
                }
                dirty = true;
            }
            batch = next_input_batch() => {
                for event in batch {
                    let event = event?;
                    match event {
                        Event::Key(key) => {
                            dirty = true;
                            match state.handle_key(key, gateway) {
                                ResumeAction::None => {}
                                ResumeAction::Exit => break 'screen Ok(None),
                                ResumeAction::Open(session_id) => break 'screen Ok(Some(session_id)),
                                ResumeAction::SetPinned { session_id, pinned } => {
                                    send_pin(sender, &mut state, session_id, pinned).await;
                                }
                                ResumeAction::Delete(session_id) => {
                                    send_delete(sender, &mut state, session_id).await;
                                }
                            }
                        }
                        Event::Paste(text) => {
                            state.paste(&text);
                            dirty = true;
                        }
                        Event::Mouse(mouse) => {
                            dirty |= state.handle_mouse(mouse, gateway);
                        }
                        Event::Resize(_, _) => {
                            dirty = true;
                        }
                        Event::FocusGained | Event::FocusLost => {}
                    }
                }
            }
        }
    }
}

/// Runs the Resume session picker standalone from `mobius resume` with no chat ID.
pub(crate) async fn standalone(
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    gateway: &mut ReadyPayload,
    cwd: Option<PathBuf>,
) -> Result<Option<mobius::SessionId>> {
    let _guard = TerminalGuard::alternate()?;
    let mut terminal = Screen::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))?;
    let context = ResumeContext {
        current_session_id: None,
        current_workspace_id: None,
        current_cwd: cwd.map(|path| path.display().to_string()),
    };
    run(&mut terminal, sender, events, gateway, context).await
}

async fn maybe_request_preview(
    sender: &GatewaySender,
    state: &mut ResumeState,
    gateway: &ReadyPayload,
) {
    let Some(session_id) = state.needs_preview(gateway) else {
        return;
    };
    let request_id: Arc<str> = crate::fresh_id();
    state
        .previews
        .insert(session_id.share(), PreviewEntry::Loading);
    state.pending_preview = Some((Arc::clone(&request_id), session_id.share()));
    if let Err(error) = sender
        .send(ClientMessage::GetSessionHistory {
            request_id,
            session_id: session_id.share(),
            before: None,
        })
        .await
    {
        state.pending_preview = None;
        state
            .previews
            .insert(session_id, PreviewEntry::Error(error.to_string()));
    }
}

async fn send_pin(
    sender: &GatewaySender,
    state: &mut ResumeState,
    session_id: mobius::SessionId,
    pinned: bool,
) {
    let request_id: Arc<str> = crate::fresh_id();
    match sender
        .send(ClientMessage::SetSessionPinned {
            request_id: Arc::clone(&request_id),
            session_id,
            pinned,
        })
        .await
    {
        Ok(()) => {
            state.pending_mutation = Some(request_id);
            state.notice = Some((
                if pinned { "Pinned" } else { "Unpinned" }.into(),
                Role::Success,
            ));
        }
        Err(error) => {
            state.notice = Some((error.to_string(), Role::Error));
        }
    }
}

async fn send_delete(
    sender: &GatewaySender,
    state: &mut ResumeState,
    session_id: mobius::SessionId,
) {
    let request_id: Arc<str> = crate::fresh_id();
    match sender
        .send(ClientMessage::DeleteSessions {
            request_id: Arc::clone(&request_id),
            session_ids: vec![session_id.share()],
            selection: SessionFileSelection::All,
        })
        .await
    {
        Ok(()) => {
            state.pending_mutation = Some(request_id);
            state.previews.remove(&session_id);
            state.notice = Some(("Deleted session".into(), Role::Warning));
        }
        Err(error) => {
            state.notice = Some((error.to_string(), Role::Error));
        }
    }
}

fn handle_frame(
    message: ServerMessage,
    gateway: &mut ReadyPayload,
    state: &mut ResumeState,
    refresh_request: &mut Option<Arc<str>>,
) -> Option<ServerFrame> {
    match message {
        ServerMessage::Ready { payload } => {
            gateway.update(payload);
            None
        }
        ServerMessage::Sessions {
            request_id,
            sessions,
        } => {
            let ours = request_id.is_none()
                || refresh_request
                    .as_deref()
                    .is_some_and(|pending| request_id.as_deref() == Some(pending));
            if ours {
                if request_id.is_some() {
                    *refresh_request = None;
                }
                gateway.sessions = sessions;
                None
            } else {
                gateway.sessions = sessions.clone(); // rules-allow: keep local list synced while preserving reply for waiter
                Some(ServerFrame::new(ServerMessage::Sessions {
                    request_id,
                    sessions,
                }))
            }
        }
        ServerMessage::SessionsChanged { sessions, .. } => {
            apply_session_changes(&mut gateway.sessions, sessions);
            None
        }
        ServerMessage::Bots { bots, .. } => {
            gateway.bots = bots;
            None
        }
        ServerMessage::SessionHistory {
            request_id,
            session_id,
            page,
            next,
        } => {
            let matches_preview = state
                .pending_preview
                .as_ref()
                .is_some_and(|(pending_id, _)| *pending_id == request_id);
            if matches_preview {
                state.pending_preview = None;
                state.record_preview_page(session_id, &page);
                None
            } else {
                Some(ServerFrame::new(ServerMessage::SessionHistory {
                    request_id,
                    session_id,
                    page,
                    next,
                }))
            }
        }
        ServerMessage::Accepted { request_id }
            if state.pending_mutation.as_deref() == Some(request_id.as_ref()) =>
        {
            state.pending_mutation = None;
            None
        }
        ServerMessage::Rejected {
            request_id,
            code,
            message,
            fatal,
        } => {
            if state
                .pending_preview
                .as_ref()
                .is_some_and(|(pending_id, _)| *pending_id == request_id)
            {
                if let Some((_, session_id)) = state.pending_preview.take() {
                    state
                        .previews
                        .insert(session_id, PreviewEntry::Error(message.to_string()));
                }
                return None;
            }
            if state.pending_mutation.as_deref() == Some(request_id.as_ref()) {
                state.pending_mutation = None;
                state.notice = Some((message.to_string(), Role::Error));
                return None;
            }
            Some(ServerFrame::new(ServerMessage::Rejected {
                request_id,
                code,
                message,
                fatal,
            }))
        }
        other => Some(ServerFrame::new(other)),
    }
}
