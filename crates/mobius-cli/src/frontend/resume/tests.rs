use std::sync::Arc;

use mobius::backend::checkpoint::{ExecutionOutcome, ExecutionStats, SessionKind};
use mobius::protocol::{
    MessageAuthor, MessageDelivery, MessageEvent, ModelStepContentPhase, SessionContext,
};
use mobius_gateway::wire::{
    ReadyPayload, SessionActivity, SessionActivityState, SessionRecord, TranscriptItem,
    TranscriptItemContent, TranscriptItemState, TranscriptPage,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::state::{
    Density, ResumeAction, ResumeContext, ResumeFocus, ResumeState, ScopeFilter, SortOrder,
    StatusFilter,
};
use super::view::render_at;
use crate::frontend::fixtures;

fn session_record(
    id: &str,
    title: &str,
    workspace: Option<(&str, &str)>,
    pinned: bool,
    timestamps: (i64, i64),
    state: SessionActivityState,
) -> SessionRecord {
    let (updated_at, created_at) = timestamps;
    SessionRecord {
        kind: SessionKind::Chat,
        session_id: mobius::SessionId::new(id).expect("valid session id"),
        session_context: SessionContext {
            owner_id: "bot-a".into(),
            workspace_id: workspace.map(|(id, _)| id.to_owned()),
            workspace_label: workspace.map(|(_, label)| label.to_owned()),
            ..SessionContext::default()
        },
        parent_session_id: None,
        parent_sequence: None,
        sequence: 1,
        first_user_message: Some(format!("First prompt for {title}")),
        execution_stats: ExecutionStats::default(),
        title: Some(title.into()),
        pinned,
        activity: SessionActivity {
            state,
            last_outcome: Some(ExecutionOutcome::Completed),
            ..SessionActivity::default()
        },
        created_at,
        updated_at,
    }
}

fn gateway_with_sessions() -> ReadyPayload {
    let mut gateway = fixtures::ready(vec![fixtures::bot("bot-a")]);
    gateway.sessions = vec![
        session_record(
            "sess-1",
            "Fix iOS transcript updates",
            Some(("ws-mobius", "/work/mobius")),
            false,
            (1_000_000 - 5, 1_000_000 - 90),
            SessionActivityState::Idle,
        ),
        session_record(
            "sess-2",
            "inkling rl",
            Some(("ws-mobius", "/work/mobius")),
            true,
            (1_000_000 - 44, 1_000_000 - 50),
            SessionActivityState::AwaitingApproval,
        ),
        session_record(
            "sess-3",
            "Release CLI 0.18.4",
            Some(("ws-other", "/work/other")),
            false,
            (1_000_000 - 10, 1_000_000 - 20),
            SessionActivityState::Idle,
        ),
    ];
    gateway
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(character: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
}

#[test]
fn filters_sorts_searches_and_opens_sessions() {
    let gateway = gateway_with_sessions();
    let mut state = ResumeState::new(
        ResumeContext {
            current_session_id: None,
            current_workspace_id: Some("ws-mobius".into()),
            current_cwd: Some("/work/mobius".into()),
        },
        &gateway,
    );

    // Defaults to Cwd scope when the current workspace has sessions, sorted by updated_at desc.
    assert_eq!(state.scope, ScopeFilter::Cwd);
    let ids = |state: &ResumeState| -> Vec<String> {
        state
            .filtered_indices(&gateway)
            .into_iter()
            .map(|idx| gateway.sessions[idx].session_id.to_string())
            .collect()
    };
    assert_eq!(ids(&state), vec!["sess-1", "sess-2"]);

    // Tab focuses Filter, Right toggles to All.
    state.handle_key(key(KeyCode::Tab), &gateway);
    assert_eq!(state.focus, ResumeFocus::Filter);
    state.handle_key(key(KeyCode::Right), &gateway);
    assert_eq!(state.scope, ScopeFilter::All);
    assert_eq!(ids(&state), vec!["sess-1", "sess-3", "sess-2"]);

    // Tab focuses Status, Right cycles All -> Pinned -> NeedsYou.
    state.handle_key(key(KeyCode::Tab), &gateway);
    assert_eq!(state.focus, ResumeFocus::Status);
    state.handle_key(key(KeyCode::Right), &gateway);
    assert_eq!(state.status, StatusFilter::Pinned);
    assert_eq!(ids(&state), vec!["sess-2"]);
    state.handle_key(key(KeyCode::Right), &gateway);
    assert_eq!(state.status, StatusFilter::NeedsYou);
    assert_eq!(ids(&state), vec!["sess-2"]);
    state.handle_key(key(KeyCode::Right), &gateway);
    assert_eq!(state.status, StatusFilter::All);

    // Tab focuses Sort, Right switches Updated -> Created.
    state.handle_key(key(KeyCode::Tab), &gateway);
    assert_eq!(state.focus, ResumeFocus::Sort);
    state.handle_key(key(KeyCode::Right), &gateway);
    assert_eq!(state.sort, SortOrder::Created);
    assert_eq!(ids(&state), vec!["sess-3", "sess-2", "sess-1"]);

    // Typing jumps back to Search and filters immediately; first Esc clears query, second exits.
    state.handle_key(key(KeyCode::Char('i')), &gateway);
    state.handle_key(key(KeyCode::Char('n')), &gateway);
    state.handle_key(key(KeyCode::Char('k')), &gateway);
    assert_eq!(state.focus, ResumeFocus::Search);
    assert_eq!(ids(&state), vec!["sess-2"]);
    assert_eq!(
        state.handle_key(key(KeyCode::Enter), &gateway),
        ResumeAction::Open(mobius::SessionId::new("sess-2").expect("id"))
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Esc), &gateway),
        ResumeAction::None
    );
    assert!(state.query.is_empty());
    assert_eq!(
        state.handle_key(key(KeyCode::Esc), &gateway),
        ResumeAction::Exit
    );
}

#[test]
fn pin_delete_confirmation_comfy_and_preview_render_cleanly() {
    let gateway = gateway_with_sessions();
    let mut state = ResumeState::new(ResumeContext::default(), &gateway);
    assert_eq!(state.scope, ScopeFilter::All);

    // Pin toggles selected session.
    assert_eq!(
        state.handle_key(ctrl('p'), &gateway),
        ResumeAction::SetPinned {
            session_id: mobius::SessionId::new("sess-1").expect("id"),
            pinned: true,
        }
    );

    // Delete asks for confirmation first; Esc cancels, y confirms.
    assert_eq!(state.handle_key(ctrl('d'), &gateway), ResumeAction::None);
    assert!(state.confirm_delete.is_some());
    assert_eq!(
        state.handle_key(key(KeyCode::Esc), &gateway),
        ResumeAction::None
    );
    assert!(state.confirm_delete.is_none());
    state.handle_key(ctrl('d'), &gateway);
    assert_eq!(
        state.handle_key(key(KeyCode::Char('y')), &gateway),
        ResumeAction::Delete(mobius::SessionId::new("sess-1").expect("id"))
    );

    // Toggle comfy density and preview pane, then populate preview transcript and draw.
    state.handle_key(ctrl('o'), &gateway);
    assert_eq!(state.density, Density::Comfy);
    state.handle_key(ctrl('t'), &gateway);
    assert!(state.preview_open);
    let wanted = state.needs_preview(&gateway).expect("preview request");
    assert_eq!(&*wanted, "sess-1");
    state.record_preview_page(
        wanted,
        &TranscriptPage {
            items: vec![
                Arc::new(TranscriptItem {
                    id: "u1".into(),
                    turn_id: None,
                    recorded_at_ms: 0,
                    state: TranscriptItemState::Complete,
                    terminal: false,
                    starts_turn: true,
                    resumed: false,
                    inherited: false,
                    target: None,
                    content: TranscriptItemContent::Message {
                        message: MessageEvent {
                            author: MessageAuthor::User,
                            delivery: MessageDelivery::Turn,
                            text: "Check the transcript update".into(),
                            attachments: Vec::new(),
                            reply: None,
                            message_target: None,
                        },
                    },
                }),
                Arc::new(TranscriptItem {
                    id: "a1".into(),
                    turn_id: None,
                    recorded_at_ms: 0,
                    state: TranscriptItemState::Complete,
                    terminal: true,
                    starts_turn: false,
                    resumed: false,
                    inherited: false,
                    target: None,
                    content: TranscriptItemContent::Assistant {
                        phase: ModelStepContentPhase::FinalAnswer,
                        text: "Updated the live reducer.".into(),
                        annotations: Vec::new(),
                    },
                }),
            ],
            rows: Vec::new(),
        },
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 20)).expect("terminal");
    terminal
        .draw(|frame| render_at(frame, &mut state, &gateway, 1_000_000))
        .expect("draw");
    let screen = terminal.backend().to_string();
    assert!(screen.contains("Resume a previous session"));
    assert!(screen.contains("Fix iOS transcript updates"));
    assert!(screen.contains("5s ago"));
    assert!(screen.contains("Check the transcript update"));
    assert!(screen.contains("Updated the live reducer."));
    assert!(screen.contains("1 / 3 · 0%"));
    assert!(screen.contains("^o compact"));
}

#[test]
fn resume_picker_stays_usable_on_short_screens() {
    let gateway = gateway_with_sessions();
    let mut state = ResumeState::new(
        ResumeContext {
            current_session_id: None,
            current_workspace_id: Some("ws-mobius".into()),
            current_cwd: Some("/work/mobius".into()),
        },
        &gateway,
    );

    for (width, height) in [(60, 7), (40, 5)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| render_at(frame, &mut state, &gateway, 1_000_000))
            .expect("draw short resume");
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("Fix iOS transcript"),
            "session list missing on {width}x{height}:\n{screen}"
        );
    }
}
