use super::support::*;
use super::*;
use mobius::backend::sandbox;
use mobius::protocol::{
    FrontendActionListItem, FrontendEvent, FrontendListItemState, FrontendWidgetContent,
};
use ratatui::crossterm::event::{KeyEventKind, MouseEvent, MouseEventKind};

fn publish(state: &mut TuiState, running: usize, completed: usize) {
    let items = (0..running + completed)
        .map(|i| FrontendActionListItem {
            id: format!("handle-{i}").into(),
            text: format!("echo\njob-{i}"),
            outcome: (i >= running).then(|| "exited with code 0".into()),
            state: if i < running {
                FrontendListItemState::InProgress
            } else {
                FrontendListItemState::Completed
            },
            actions: Vec::new(),
        })
        .collect();
    let widget = FrontendWidget {
        content: Some(FrontendWidgetContent::ActionList {
            title: "Running commands".into(),
            items,
            actions: Vec::new(),
        }),
        count: Some(running),
        icon_only: true,
        ..FrontendWidget::new(
            sandbox::RUNNING_COMMANDS_WIDGET,
            FrontendSlot::ComposerFooter,
            "old sandbox indicator",
        )
    };
    state.handle_agent_event(
        EventMsg::Frontend(FrontendEvent::Widget {
            capability: sandbox::MANIFEST.id.into(),
            item: Arc::new(widget),
        }),
        Vec::new(),
    );
}

fn screen(state: &mut TuiState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| view::render(frame, state, &default_catalog()))
        .unwrap();
    terminal.backend().to_string()
}

fn toggle() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)
}

#[test]
fn status_moves_only_the_sandbox_count_and_keeps_recent_results_discoverable() {
    let mut state = state();
    state.widgets.push((
        "another-owner".into(),
        Arc::new(FrontendWidget::new(
            sandbox::RUNNING_COMMANDS_WIDGET,
            FrontendSlot::ComposerFooter,
            "other capability",
        )),
    ));
    assert!(!screen(&mut state, 100, 20).contains("Ctrl+G"));
    publish(&mut state, 1, 2);
    let wide = screen(&mut state, 100, 20);
    assert!(wide.contains("möbius · ready · 1 background command running (Ctrl+G to expand)"));
    assert!(wide.contains("other capability"));
    assert!(!wide.contains("old sandbox indicator"));
    assert!(!wide.contains("handle-"));
    publish(&mut state, 2, 2);
    assert!(screen(&mut state, 100, 20).contains("2 background commands running"));
    assert!(screen(&mut state, 40, 20).contains("2 running (Ctrl+G)"));
    state.disconnected = true;
    assert!(!screen(&mut state, 100, 20).contains("commands running"));
    state.handle_key(toggle(), &default_catalog());
    assert!(screen(&mut state, 100, 20).contains("Background commands · last reported"));
    state.handle_key(toggle(), &default_catalog());
    state.disconnected = false;
    publish(&mut state, 0, 3);
    assert!(screen(&mut state, 100, 20).contains("recent background commands (Ctrl+G to expand)"));
    state.handle_key(toggle(), &default_catalog());
    let popup = screen(&mut state, 100, 32);
    assert!(popup.contains("Completed · handle-2"));
    assert!(popup.contains("echo job-2"));
    assert!(popup.contains("exited with code 0"));
}

#[test]
fn popup_tracks_live_updates_without_scrolling_or_editing_the_chat() {
    let mut state = state();
    publish(&mut state, 1, 8);
    state.insert_text("draft stays");
    state.composer.cursor = 5;
    let catalog = default_catalog();
    state.handle_key(toggle(), &catalog);
    let popup = screen(&mut state, 52, 20);
    assert!(popup.contains("Background commands"));
    assert!(popup.contains("Running · handle-0"));
    assert!(popup.contains("draft stays"));
    assert!(!popup.contains('█'));
    assert!(!popup.contains("handle-8"));
    let wheel = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 2,
        row: 2,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(state.handle_mouse(wheel), (true, UiAction::None));
    assert_eq!(state.transcript_viewport.effective_scroll(), 0);
    state.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &catalog);
    assert!(screen(&mut state, 52, 20).contains("Completed · handle-8"));
    for code in [
        KeyCode::Char('x'),
        KeyCode::Enter,
        KeyCode::Backspace,
        KeyCode::Left,
    ] {
        assert_eq!(
            state.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &catalog),
            UiAction::None
        );
    }
    assert_eq!(state.composer.text, "draft stays");
    assert_eq!(state.composer.cursor, 5);
    publish(&mut state, 0, 1);
    let updated = screen(&mut state, 100, 20);
    assert!(updated.contains("Completed · handle-0"));
    assert!(!updated.contains("Running · handle-0"));
    state.handle_key(
        KeyEvent {
            kind: KeyEventKind::Repeat,
            ..toggle()
        },
        &catalog,
    );
    assert!(state.preview.is_some());
    state.handle_key(toggle(), &catalog);
    assert!(state.preview.is_none());
    assert!(!screen(&mut state, 100, 20).contains("handle-0"));
}

#[test]
fn dismissing_popup_does_not_accept_or_abort_an_incoming_approval() {
    let mut state = state();
    publish(&mut state, 1, 0);
    let catalog = default_catalog();
    state.insert_text("unfinished draft");
    state.handle_key(toggle(), &catalog);
    state.begin_approval(ExecApprovalRequestEvent {
        id: "decision".into(),
        turn_id: "turn".into(),
        calls: vec![],
        reason: "confirm".into(),
    });
    for code in [KeyCode::Enter, KeyCode::Esc] {
        assert_eq!(
            state.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &catalog),
            UiAction::None
        );
    }
    assert!(state.preview.is_none());
    assert!(state.approval().is_some());
    state.remove_approval("decision");
    assert_eq!(state.composer.text, "unfinished draft");
}
