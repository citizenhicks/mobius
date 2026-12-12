use super::support::*;
use super::*;
use crate::frontend::fixtures;
use mobius::backend::checkpoint::{ExecutionOutcome, ExecutionStats, SessionKind};
use mobius::protocol::SessionContext;
use mobius_gateway::wire::{SessionActivity, SessionActivityState, SessionRecord};

fn record(
    id: &str,
    title: &str,
    workspace: Option<(&str, &str)>,
    bot_id: &str,
    pinned: bool,
    updated_at: i64,
    activity_state: SessionActivityState,
) -> SessionRecord {
    SessionRecord {
        kind: SessionKind::Chat,
        session_id: mobius::SessionId::new(id).expect("valid session id"),
        session_context: SessionContext {
            owner_id: bot_id.into(),
            workspace_id: workspace.map(|(id, _)| id.to_owned()),
            workspace_label: workspace.map(|(_, label)| label.to_owned()),
            ..SessionContext::default()
        },
        parent_session_id: None,
        parent_sequence: None,
        sequence: 1,
        first_user_message: Some(title.into()),
        execution_stats: ExecutionStats::default(),
        title: Some(title.into()),
        pinned,
        activity: SessionActivity {
            state: activity_state,
            last_outcome: Some(ExecutionOutcome::Completed),
            ..SessionActivity::default()
        },
        created_at: updated_at - 10_000,
        updated_at,
    }
}

fn populated_tasks_state() -> TuiState {
    let mut tui = state();
    let bots = vec![fixtures::bot("bot-a"), fixtures::bot("bot-b")];
    let current_id = mobius::SessionId::new("sess-current").expect("id");
    let sessions = vec![
        record(
            "sess-current",
            "inkling rl",
            Some(("ws-mobius", "/work/mobius")),
            "bot-a",
            true,
            1_000_000 - 44_000,
            SessionActivityState::Idle,
        ),
        record(
            "sess-approval",
            "Release CLI 0.18.4",
            Some(("ws-mobius", "/work/mobius")),
            "bot-a",
            false,
            1_000_000 - 20_000,
            SessionActivityState::AwaitingApproval,
        ),
        record(
            "sess-other",
            "Fix iOS transcript updates",
            Some(("ws-other", "/work/other")),
            "bot-b",
            false,
            1_000_000 - 5_000,
            SessionActivityState::Running,
        ),
    ];
    tui.tasks_centre
        .sync(&sessions, &bots, Some(&current_id), Some("ws-mobius"));
    tui
}

#[test]
fn esc_toggles_tasks_centre_when_idle_and_interrupts_when_working() {
    let catalog = default_catalog();
    let mut tui = populated_tasks_state();

    // Idle Esc opens Tasks Centre, second Esc closes it.
    assert!(!tui.tasks_centre.open);
    assert_eq!(
        tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog),
        UiAction::None
    );
    assert!(tui.tasks_centre.open);
    assert_eq!(
        tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog),
        UiAction::None
    );
    assert!(!tui.tasks_centre.open);

    // While working, Esc interrupts the turn instead of opening Tasks Centre.
    tui.start_turn("turn-1".into());
    assert_eq!(
        tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog),
        UiAction::submit(Op::Interrupt {
            turn_id: "turn-1".into(),
        })
    );
    assert!(!tui.tasks_centre.open);

    // Ctrl-B still toggles Tasks Centre while a turn is running.
    assert_eq!(
        tui.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::None
    );
    assert!(tui.tasks_centre.open);
    assert_eq!(
        tui.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::None
    );
    assert!(!tui.tasks_centre.open);
}

#[test]
fn tasks_centre_groups_filters_pins_and_renders_split_pane() {
    let catalog = default_catalog();
    let mut tui = populated_tasks_state();
    tui.push("Active conversation message", TranscriptTone::Assistant);

    // Open with Esc: pre-selects current session ("inkling rl", which is pinned).
    tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog);
    assert!(tui.tasks_centre.open);

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut tui, &catalog))
        .expect("draw");
    let screen = terminal.backend().to_string();
    assert!(screen.contains("Tasks Centre"));
    assert!(screen.contains("by Workspace"));
    assert!(screen.contains("All 3"));
    assert!(screen.contains("Needs you 1"));
    assert!(screen.contains("Pinned"));
    assert!(screen.contains("inkling rl"));
    assert!(screen.contains("Release CLI 0.18.4"));
    assert!(screen.contains("Active conversation message"));

    // Move down to Release CLI 0.18.4 and press p to pin it.
    tui.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &catalog);
    assert_eq!(
        tui.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &catalog
        ),
        UiAction::SetSessionPinned {
            session_id: mobius::SessionId::new("sess-approval").expect("id"),
            pinned: true,
        }
    );

    // Tab filters to Needs you (1 item), Enter opens it and closes Tasks Centre.
    tui.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &catalog);
    assert_eq!(
        tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &catalog),
        UiAction::Resume(mobius::SessionId::new("sess-approval").expect("id"))
    );
    assert!(!tui.tasks_centre.open);

    // Reopen, toggle grouping with g, press / to jump into Resume picker.
    tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog);
    tui.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
        &catalog,
    );
    assert_eq!(
        tui.tasks_centre.group_by,
        super::super::tasks_centre::TasksGroupBy::Bot
    );
    assert_eq!(
        tui.handle_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &catalog
        ),
        UiAction::ResumePicker
    );
    assert!(!tui.tasks_centre.open);
}
