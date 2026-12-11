use super::support::*;
use super::*;

#[test]
fn transcript_shortcuts_preserve_composer_edits_and_interrupt_without_selection() {
    let catalog = default_catalog();
    let mut state = state();
    state.push("select me", TranscriptTone::Assistant);
    let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .unwrap();
    state.insert_text("draft");
    state.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), &catalog);
    assert!(!state.reader.has_selection());
    assert_eq!(state.composer.text, "draft");
    state.composer.text.clear();
    state.composer.cursor = 0;
    state.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &catalog);
    assert!(state.reader.has_selection());
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::CopyTranscript("s".into())
    );
    state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog);
    assert!(!state.reader.has_selection());
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::CopyTranscript("select me".into())
    );
    state.start_turn("working".into());
    assert_ne!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::CopyTranscript("select me".into())
    );
}

#[test]
fn composer_dispatches_commands_and_active_turn_steering() {
    let catalog = default_catalog();
    let mut idle = state();
    idle.composer.text = "/exit".into();
    idle.composer.cursor = idle.composer.text.len();

    assert_eq!(idle.submit_input(&catalog), UiAction::Exit);

    let mut working = state();
    working.start_turn("turn".into());
    working.composer.text = "change direction".into();
    working.composer.cursor = working.composer.text.len();

    assert_eq!(
        working.submit_input(&catalog),
        UiAction::submit(Op::Message {
            message: MessageSubmission {
                author: MessageAuthor::User,
                text: "change direction".into(),
                attachments: Vec::new(),
                reply: None,
                requested_delivery: None,
                target_turn_id: Some("turn".into()),
            },
        })
    );
}

#[test]
fn file_picker_requires_confirmation_before_delete() {
    let file = mobius::protocol::SessionFileReference {
        id: "file-1".into(),
        name: "report.txt".into(),
        size: 5,
        media_type: "text/plain".into(),
    };
    let mut state = state();
    state.open_session_files(vec![mobius::protocol::SessionFileRecord {
        origin: mobius::protocol::SessionFileOrigin::Agent,
        file: file.clone(),
        modified_at_ms: 0,
    }]);

    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            &default_catalog(),
        ),
        UiAction::ConfirmDeleteFile(file.clone())
    );
    state.confirm_delete_file(file);
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &default_catalog(),
        ),
        UiAction::Gateway(crate::frontend::catalog::GatewayAction::DeleteStoredFile(
            "file-1".into()
        ))
    );
}

#[test]
fn remote_workspace_inventory_does_not_read_the_client_filesystem() {
    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::write(workspace.path().join("client-only.rs"), "").expect("client file");
    let mut catalog = catalog(workspace.path());
    catalog.set_workspace_paths(["server-only.rs".into()]);

    assert!(catalog.reference_suggestions('@', "client").is_empty());
    assert_eq!(
        catalog.reference_suggestions('@', "server")[0].value,
        "server-only.rs"
    );
}

#[test]
fn composer_rejects_input_over_the_protocol_limit() {
    let mut state = state();
    state.insert_paste(&"x".repeat(mobius::protocol::MAX_MESSAGE_BYTES));
    state.insert_text("x");

    assert_eq!(
        (
            state
                .composer
                .pastes
                .values()
                .map(String::len)
                .sum::<usize>(),
            state.input_limit_reached,
        ),
        (mobius::protocol::MAX_MESSAGE_BYTES, true)
    );
}

#[test]
fn ctrl_c_aborts_approval_and_restores_draft() {
    let catalog = default_catalog();
    let mut state = state();
    state.composer.text = "draft".into();
    state.composer.cursor = state.composer.text.len();
    state.begin_approval(mobius::protocol::ExecApprovalRequestEvent {
        id: "approval".into(),
        turn_id: "turn".into(),
        calls: Vec::new(),
        reason: "test".into(),
    });
    state.handle_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        &catalog,
    );

    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::submit(Op::ExecApproval {
            id: "approval".into(),
            decision: ReviewDecision::Abort,
        })
    );
    assert_eq!(state.composer.text, "draft");
}

#[test]
fn active_turn_preserves_attachment_draft_instead_of_steering() {
    let mut state = state();
    state.start_turn("turn".into());
    state.composer.text = "next request".into();
    state.composer.cursor = state.composer.text.len();
    state.composer.attachments.push(attachment("report.pdf"));

    assert_eq!(state.submit_input(&default_catalog()), UiAction::None);
    assert_eq!(state.composer.text, "next request");
    assert_eq!(state.composer.attachments, vec![attachment("report.pdf")]);
}

fn attachment(name: &str) -> mobius::protocol::SessionFileReference {
    mobius::protocol::SessionFileReference {
        id: "3d46beff-7e84-46ea-859a-e66b4614a79b".into(),
        name: name.into(),
        size: 4,
        media_type: if std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            "application/pdf"
        } else {
            "image/png"
        }
        .into(),
    }
}

#[test]
fn queued_approvals_keep_the_draft_until_the_last_decision() {
    let mut state = state();
    let catalog = default_catalog();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    state.composer.text = "continue after both approvals".into();
    state.composer.cursor = state.composer.text.len();
    for suffix in ["a", "b"] {
        state.handle_agent_event(
            EventMsg::ExecApprovalRequest(mobius::protocol::ExecApprovalRequestEvent {
                id: format!("approval-{suffix}").into(),
                turn_id: format!("turn-{suffix}").into(),
                calls: Vec::new(),
                reason: format!("@bot-{suffix}: approve work"),
            }),
            Vec::new(),
        );
    }
    for suffix in ["a", "b"] {
        assert_eq!(*state.approval().unwrap().id, format!("approval-{suffix}"));
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains(&format!("@bot-{suffix}: approve work")));
        assert!(state.composer.text.is_empty());
        let approved = UiAction::submit(Op::ExecApproval {
            id: format!("approval-{suffix}").into(),
            decision: ReviewDecision::Approved,
        });
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        if suffix == "a" {
            assert_eq!(
                state.handle_key(key(KeyCode::Char('y')), &catalog),
                UiAction::None,
            );
            assert_eq!(state.composer.text, "y");
            assert_eq!(state.handle_key(key(KeyCode::Enter), &catalog), approved);
        } else {
            // A digit picks a card choice at once; letters would have typed a reason.
            assert_eq!(
                state.handle_key(key(KeyCode::Char('1')), &catalog),
                approved
            );
        }
    }
    assert_eq!(state.composer.text, "continue after both approvals");
    assert!(state.approval().is_none());
    assert!(state.is_working());
}

#[test]
fn a_message_typed_while_disconnected_stays_in_the_composer() {
    let mut state = state();
    state.disconnected = true;
    state.composer.text = "hello again".into();
    state.composer.cursor = state.composer.text.len();

    assert_eq!(state.submit_input(&default_catalog()), UiAction::None);
    assert_eq!(state.composer.text, "hello again");
}

#[test]
fn composer_navigation_ctrl_c_draft_slash_args_and_mouse_scroll() {
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};

    let catalog = default_catalog();
    let mut state = state();
    state.composer_history.push_back("previous prompt".into());

    // Multiline Up/Down navigates lines before falling back to history.
    state.composer.text = "alpha beta\ngamma".into();
    state.composer.cursor = state.composer.text.len();
    state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &catalog);
    assert_eq!(
        state.composer.cursor, 5,
        "Up should move to column 5 on line 1"
    );
    state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &catalog);
    assert_eq!(state.composer.cursor, state.composer.text.len());

    // Word motion and Ctrl-K kill to end of line.
    state.composer.cursor = 0;
    state.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), &catalog);
    assert_eq!(state.composer.cursor, 5);
    state.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &catalog,
    );
    assert_eq!(state.composer.text, "alpha\ngamma");

    // First Ctrl-C clears a non-empty idle draft; second Ctrl-C exits.
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::None
    );
    assert!(
        state.composer.text.is_empty(),
        "Ctrl-C should clear draft before exiting"
    );
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &catalog
        ),
        UiAction::Exit
    );

    // Enter on a slash command that requires arguments completes with a trailing space.
    state.composer.text = "/ren".into();
    state.composer.cursor = state.composer.text.len();
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &catalog),
        UiAction::None
    );
    assert_eq!(state.composer.text, "/rename ");

    // Mouse wheel triggers earlier-history load at scroll top, and is ignored while a picker is open.
    state.history_cursor = Some(mobius_gateway::wire::HistoryCursor {
        session_id: mobius::SessionId::new("session-1").expect("valid session id"),
        before_sequence: 10,
    });
    let scroll_up = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        state.handle_mouse(scroll_up).1,
        UiAction::LoadEarlierHistory
    );
    state.confirm_delete_current_session();
    assert_eq!(state.handle_mouse(scroll_up), (false, UiAction::None));

    // Editing a recalled history entry keeps the stashed draft recoverable via Down.
    let mut history_state = state_with_history(&["first prompt"]);
    history_state.composer.text = "in progress".into();
    history_state.composer.cursor = history_state.composer.text.len();
    history_state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &catalog);
    assert_eq!(history_state.composer.text, "first prompt");
    history_state.handle_key(
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        &catalog,
    );
    assert_eq!(history_state.composer.text, "first prompt!");
    history_state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &catalog);
    assert_eq!(history_state.composer.text, "in progress");

    // Ctrl-C clearing a recalled entry resets history navigation so new text is stashed on Up.
    history_state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &catalog);
    assert_eq!(history_state.composer.text, "first prompt");
    history_state.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &catalog,
    );
    assert!(
        history_state.composer.text.is_empty(),
        "Ctrl-C should clear recalled history entry"
    );
    history_state.insert_text("fresh draft");
    history_state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &catalog);
    assert_eq!(history_state.composer.text, "first prompt");
    history_state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &catalog);
    assert_eq!(history_state.composer.text, "fresh draft");
}

fn state_with_history(entries: &[&str]) -> TuiState {
    let mut tui = state();
    for entry in entries {
        tui.composer_history.push_back((*entry).into());
    }
    tui
}
