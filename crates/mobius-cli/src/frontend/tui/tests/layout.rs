use ratatui::layout::Position;

use super::support::*;
use super::*;

#[test]
fn composer_leaves_horizontal_inset_and_stays_compact_vertically() {
    let mut state = state();
    // Exactly fills the 12-column inner area without wrapping the cursor.
    state.insert_text("123456789");
    let mut terminal = Terminal::new(TestBackend::new(16, 16)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &default_catalog()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let row = |y| (0..16).map(|x| buffer[(x, y)].symbol()).collect::<String>();
    assert!(row(12).starts_with('⢰') && row(12).ends_with('⡆'));
    assert_eq!(row(13), "⢸ » 123456789  ⡇");
    assert_eq!(row(14), format!("⠸{}⠇", "⠄".repeat(14)));
    assert_eq!(
        terminal.get_cursor_position().expect("cursor"),
        Position::new(13, 13)
    );
}

#[test]
fn compact_composer_drops_padding_before_hiding_the_cursor() {
    let mut state = state();
    let mut terminal = Terminal::new(TestBackend::new(5, 6)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &default_catalog()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(1, 3)].symbol(), "»");
    assert_eq!(
        terminal.get_cursor_position().expect("cursor"),
        Position::new(3, 3)
    );
}

#[test]
fn capped_composer_keeps_a_wide_wrapped_cursor_visible() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();
    state.composer.text = "界".repeat(200);
    state.composer.cursor = state.composer.text.len();
    let mut terminal = Terminal::new(TestBackend::new(20, 10)).expect("terminal");

    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw");

    let screen = terminal.backend().to_string();
    assert!(!screen.contains('█'));
    let cursor = terminal.get_cursor_position().expect("cursor");
    assert!(
        cursor.x >= 2 && cursor.x < 18 && cursor.y >= 1 && cursor.y < 9,
        "wide wrapped cursor {cursor:?} out of composer bounds:\n{screen}"
    );
    assert!(
        screen.contains('界'),
        "expected wide characters in capped composer:\n{screen}"
    );
}

#[test]
fn welcome_header_renders_thinkingsand_moon_and_hint() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();
    let mut terminal = Terminal::new(TestBackend::new(72, 16)).expect("terminal");

    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw");

    let screen = terminal.backend().to_string();
    assert!(screen.contains("möbius"));
    assert!(screen.contains("Esc tasks centre · /resume chats · /help"));
    let buffer = terminal.backend().buffer();
    let sand = current().color(Role::ThinkingSand);
    let has_sand_braille = (0..4).any(|y| {
        (1..=8).any(|x| {
            let cell = &buffer[(x, y)];
            cell.fg == sand
                && cell
                    .symbol()
                    .chars()
                    .any(|c| matches!(c, '\u{2801}'..='\u{28ff}'))
        })
    });
    assert!(
        has_sand_braille,
        "expected Thinkingsand moon braille cells in welcome header:\n{screen}"
    );
}

#[test]
fn help_command_opens_dismissible_overlay_without_touching_transcript() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();

    state.insert_text("/help");
    let action = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &catalog);
    assert_eq!(action, UiAction::None);
    assert!(state.transcript.is_empty());
    assert!(state.preview.is_some());

    let mut terminal = Terminal::new(TestBackend::new(96, 28)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw help overlay");
    let open_screen = terminal.backend().to_string();
    assert!(open_screen.contains("Help & commands"));
    assert!(open_screen.contains("Keyboard"));
    assert!(open_screen.contains("Commands"));
    assert!(open_screen.contains("esc close"));

    // Esc closes the Help overlay without opening Tasks Centre or mutating the transcript.
    let action = state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &catalog);
    assert_eq!(action, UiAction::None);
    assert!(state.preview.is_none());
    assert!(!state.tasks_centre.open);
    assert!(state.transcript.is_empty());

    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw after closing help");
    let closed_screen = terminal.backend().to_string();
    assert!(!closed_screen.contains("Help & commands"));
    assert!(closed_screen.contains("Esc tasks centre · /resume chats · /help"));
}

#[cfg(unix)]
#[tokio::test]
async fn split_editor_pane_routes_focus_keys_mouse_and_narrow_fallback() {
    use super::super::editor_pane::{EditorEvent, EditorPane, EditorSource, OpenEditorRequest};
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("notes.md");
    std::fs::write(&file, "split-pane-file-content\n").expect("write");

    let mut state = state();
    state.push("See [notes](notes.md)", TranscriptTone::Assistant);
    let mut pane = EditorPane::spawn_for_test(
        "/bin/sh",
        &[
            "-c",
            "cat \"$1\"; read -r _line",
            "sh",
            file.to_str().expect("utf8"),
        ],
        OpenEditorRequest {
            source: EditorSource::Local {
                file_path: file.clone(),
                working_dir: Some(dir.path().to_path_buf()),
                subtitle: "notes.md".into(),
            },
            title: "notes.md".into(),
            line: None,
            column: None,
            initial_size: (14, 48),
        },
    )
    .expect("spawn editor");

    // Wait for initial file output from PTY.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, pane.next_event())
            .await
            .expect("editor output timeout")
        {
            Some(EditorEvent::Output(bytes)) => {
                pane.process_output(&bytes);
                let mut check = Terminal::new(TestBackend::new(48, 14)).expect("term");
                check
                    .draw(|frame| pane.render(frame, frame.area(), true))
                    .unwrap();
                if check
                    .backend()
                    .to_string()
                    .contains("split-pane-file-content")
                {
                    break;
                }
            }
            other => panic!("unexpected editor event before output: {other:?}"),
        }
    }

    state.editor = Some(pane);
    let catalog = default_catalog();

    // Wide terminal: chat on left, editor on right.
    let mut wide = Terminal::new(TestBackend::new(100, 20)).expect("wide");
    wide.draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw wide");
    let wide_screen = wide.backend().to_string();
    assert!(wide_screen.contains("See notes"));
    assert!(wide_screen.contains("notes.md"));
    assert!(wide_screen.contains("split-pane-file-content"));

    // While editor is focused, typing goes to editor, not composer.
    state.handle_key(
        KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
        &catalog,
    );
    assert!(state.composer.text.is_empty());

    // Ctrl+] switches focus to chat; typing now enters the composer.
    state.handle_key(
        KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &catalog,
    );
    assert!(!state.editor_focused());
    state.handle_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        &catalog,
    );
    assert_eq!(state.composer.text, "h");

    // Narrow terminal shows chat when unfocused and editor fullscreen when focused.
    let mut narrow = Terminal::new(TestBackend::new(60, 16)).expect("narrow");
    narrow
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw narrow chat");
    let narrow_chat = narrow.backend().to_string();
    assert!(narrow_chat.contains("See notes"));
    assert!(narrow_chat.contains("Ctrl+] editor"));

    state.handle_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE), &catalog);
    assert!(state.editor_focused());
    narrow
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw narrow editor");
    let narrow_editor = narrow.backend().to_string();
    assert!(narrow_editor.contains("split-pane-file-content"));
    assert!(!narrow_editor.contains("See notes"));

    // Wide again: clicking left pane focuses chat; clicking × closes editor.
    wide.draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("redraw wide");
    let (changed, action) = state.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(changed);
    assert_eq!(action, UiAction::None);
    assert!(!state.editor_focused());

    // Find the × button column on row 0 and click it.
    let row0: String = (0..100)
        .map(|x| wide.backend().buffer()[(x, 0)].symbol())
        .collect();
    let close_col =
        u16::try_from(row0.chars().position(|c| c == '×').expect("close glyph")).unwrap();
    let (changed, action) = state.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: close_col,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(changed);
    assert_eq!(action, UiAction::CloseEditor);
}

#[test]
fn small_screens_keep_composer_and_top_welcome_visible_with_menus_and_long_paths() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();
    state.cwd = "/Users/example/Documents/very/long/nested/workspace/directory/path".into();
    state.agent_summary = format!("MÖBIUS @dev\nmodel: gpt-6\nworkspace: {}", state.cwd);

    // Short wide screen: compact welcome header fits without clipping row 0 off the top,
    // and composer stays visible at the bottom.
    for (width, height) in [(80, 10), (80, 8), (40, 6)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .expect("draw short welcome");
        let cursor = terminal.get_cursor_position().expect("cursor");
        let buffer = terminal.backend().buffer();
        let top_row: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
        let screen = terminal.backend().to_string();
        assert!(
            top_row.contains("möbius"),
            "top row clipped on {width}x{height}:\n{screen}"
        );
        assert!(
            !screen.contains('█')
                && cursor.x >= 2
                && cursor.y < height
                && buffer[(cursor.x - 2, cursor.y)].symbol() == "»",
            "composer cursor misplaced ({cursor:?}) on {width}x{height}:\n{screen}"
        );
    }

    // Open a full slash-command menu on a short screen: menu shrinks rather than pushing the
    // composer off the bottom.
    state.insert_text("/");
    for (width, height) in [(60, 10), (60, 8), (40, 5)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .expect("draw short menu");
        let cursor = terminal.get_cursor_position().expect("cursor");
        let buffer = terminal.backend().buffer();
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("» /")
                && !screen.contains('█')
                && cursor.x >= 1
                && cursor.y < height
                && buffer[(cursor.x - 1, cursor.y)].symbol() == "/",
            "composer pushed off or cursor misplaced ({cursor:?}) by slash menu on {width}x{height}:\n{screen}"
        );
    }

    // Ultra-short terminals drop chrome and borders before hiding the active input line.
    for (width, height) in [(30, 3), (20, 2), (20, 1)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .expect("draw ultra-short");
        let cursor = terminal.get_cursor_position().expect("cursor");
        let buffer = terminal.backend().buffer();
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("» /")
                && !screen.contains('█')
                && cursor.x >= 1
                && cursor.y < height
                && buffer[(cursor.x - 1, cursor.y)].symbol() == "/",
            "composer missing or cursor misplaced ({cursor:?}) on ultra-short {width}x{height}:\n{screen}"
        );
    }
}

#[test]
fn multiline_draft_caps_composer_height_to_preserve_transcript_on_small_screens() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();
    state.push("important transcript line", TranscriptTone::Assistant);
    state.composer.text = (0..12)
        .map(|i| format!("draft line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.composer.cursor = state.composer.text.len();

    let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw multiline small");
    let cursor = terminal.get_cursor_position().expect("cursor");
    let buffer = terminal.backend().buffer();
    let screen = terminal.backend().to_string();
    let cursor_row: String = (0..cursor.x)
        .map(|x| buffer[(x, cursor.y)].symbol())
        .collect();
    assert!(
        screen.contains("important transcript line"),
        "multiline composer crushed transcript on 60x12:\n{screen}"
    );
    assert!(
        cursor_row.ends_with("draft line 11") && !screen.contains('█'),
        "active cursor line hidden or misplaced ({cursor:?}, row={cursor_row:?}) on 60x12:\n{screen}"
    );
}

#[test]
fn approval_and_question_cards_fit_inside_short_viewports_with_composer() {
    use mobius::protocol::{
        ApprovalCall, ExecApprovalRequestEvent, FrontendAction, FrontendActionListItem,
        FrontendBlock, FrontendBlockRole, FrontendEvent, FrontendListItemState, FrontendSlot,
        FrontendSymbol, FrontendTone, FrontendWidget, FrontendWidgetContent, Op,
    };

    let catalog = default_catalog();
    let mut state = state();
    state.push("running checks", TranscriptTone::Assistant);
    let long_preview = (0..14)
        .map(|i| format!("command preview line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.begin_approval(ExecApprovalRequestEvent {
        id: "req-1".into(),
        turn_id: "turn-1".into(),
        reason: "needs shell execution".into(),
        calls: vec![ApprovalCall {
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: Default::default(),
            preview: Some(FrontendBlock {
                role: FrontendBlockRole::Tool,
                title: "Bash · cargo test".into(),
                text: long_preview,
                ..Default::default()
            }),
        }],
    });

    for (width, height) in [(72, 11), (60, 9)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .expect("draw approval small");
        let cursor = terminal.get_cursor_position().expect("cursor");
        let buffer = terminal.backend().buffer();
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("ALLOW") && screen.contains("Bash · cargo test"),
            "approval header clipped on {width}x{height}:\n{screen}"
        );
        assert!(
            screen.contains("1 Yes") && screen.contains("4 Stop the turn"),
            "approval choices clipped on {width}x{height}:\n{screen}"
        );
        assert!(
            !screen.contains('█')
                && cursor.x >= 2
                && cursor.y < height
                && buffer[(cursor.x - 2, cursor.y)].symbol() == "»",
            "composer cursor missing ({cursor:?}) under approval on {width}x{height}:\n{screen}"
        );
    }

    state.remove_approval("req-1");
    let question = FrontendWidget {
        id: "q".into(),
        slot: FrontendSlot::Attention,
        text: "Questions".into(),
        tone: FrontendTone::Neutral,
        symbol: None,
        icon_only: false,
        progress: None,
        count: Some(1),
        priority: Default::default(),
        action: None,
        content: Some(FrontendWidgetContent::ActionList {
            title: "Questions".into(),
            actions: Vec::new(),
            items: vec![FrontendActionListItem {
                id: "q1".into(),
                text: "Deploy now?".into(),
                state: FrontendListItemState::Pending,
                outcome: None,
                actions: vec![
                    FrontendAction {
                        id: "yes".into(),
                        label: "Yes".into(),
                        symbol: FrontendSymbol::Custom("check".into()),
                        tone: FrontendTone::Success,
                        op: Op::Interrupt {
                            turn_id: "turn-1".into(),
                        },
                        editor: None,
                        input_from_label: false,
                    },
                    FrontendAction {
                        id: "no".into(),
                        label: "No".into(),
                        symbol: FrontendSymbol::Custom("close".into()),
                        tone: FrontendTone::Neutral,
                        op: Op::Interrupt {
                            turn_id: "turn-1".into(),
                        },
                        editor: None,
                        input_from_label: false,
                    },
                ],
            }],
        }),
    };
    state.handle_agent_event(
        EventMsg::Frontend(FrontendEvent::Widget {
            capability: "questions".into(),
            item: Arc::new(question),
        }),
        Vec::new(),
    );

    let mut terminal = Terminal::new(TestBackend::new(60, 9)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("draw question small");
    let cursor = terminal.get_cursor_position().expect("cursor");
    let buffer = terminal.backend().buffer();
    let screen = terminal.backend().to_string();
    assert!(
        screen.contains("ASK") && screen.contains("Deploy now?") && screen.contains("1 Yes"),
        "question card clipped on 60x9:\n{screen}"
    );
    assert!(
        !screen.contains('█')
            && cursor.x >= 2
            && cursor.y < 9
            && buffer[(cursor.x - 2, cursor.y)].symbol() == "»",
        "composer cursor missing ({cursor:?}) under question on 60x9:\n{screen}"
    );
}

#[test]
fn compact_mobile_picker_expands_and_positions_hardware_cursor() {
    let catalog = default_catalog();
    let mut state = state();
    state.open_session_files(vec![
        mobius::protocol::SessionFileRecord {
            origin: mobius::protocol::SessionFileOrigin::Agent,
            file: mobius::protocol::SessionFileReference {
                id: "f1".into(),
                name: "architecture.md".into(),
                size: 120,
                media_type: "text/markdown".into(),
            },
            modified_at_ms: 0,
        },
        mobius::protocol::SessionFileRecord {
            origin: mobius::protocol::SessionFileOrigin::Agent,
            file: mobius::protocol::SessionFileReference {
                id: "f2".into(),
                name: "report.txt".into(),
                size: 42,
                media_type: "text/plain".into(),
            },
            modified_at_ms: 0,
        },
    ]);
    for ch in "rep".chars() {
        state.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &catalog,
        );
    }

    for (width, height) in [(40, 8), (36, 6)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, &mut state, &catalog))
            .expect("draw compact picker");
        let cursor = terminal.get_cursor_position().expect("cursor");
        let buffer = terminal.backend().buffer();
        let screen = terminal.backend().to_string();
        let cursor_row: String = (0..cursor.x)
            .map(|x| buffer[(x, cursor.y)].symbol())
            .collect();
        assert!(
            screen.contains("report.txt"),
            "matching picker item hidden on {width}x{height}:\n{screen}"
        );
        assert!(
            cursor_row.ends_with("rep"),
            "picker search cursor misplaced ({cursor:?}, row={cursor_row:?}) on {width}x{height}:\n{screen}"
        );
        // Compact popup expands to use the full width/height with outer frame borders at edge 0.
        assert_eq!(buffer[(0, 0)].symbol(), "┌");
        assert_eq!(buffer[(width - 1, height - 1)].symbol(), "┘");
    }
}

#[test]
fn inline_viewport_height_collapses_after_commit_and_tracks_live_streaming_and_modals() {
    let catalog = default_catalog();
    let mut state = state();
    state.transcript.clear();

    // Empty fresh session reserves compact room for welcome + composer + footer.
    let initial_h = view::inline_desired_height(&mut state, &catalog, 42, 20, 0);
    assert!(
        (7..=12).contains(&initial_h),
        "unexpected initial inline height: {initial_h}"
    );

    // Once all transcript entries have been committed to native scrollback, the inline viewport
    // collapses to just the composer + footer (4 rows on a tall mobile screen).
    state.push("committed reply", TranscriptTone::Assistant);
    let committed = state.transcript.back().expect("entry").serial;
    let idle_h = view::inline_desired_height(&mut state, &catalog, 42, 20, committed);
    assert_eq!(idle_h, 4);

    let mut terminal = Terminal::new(TestBackend::new(42, idle_h)).expect("terminal");
    terminal
        .draw(|frame| view::render_inline(frame, &mut state, &catalog, committed))
        .expect("draw compact inline");
    let cursor = terminal.get_cursor_position().expect("cursor");
    let buffer = terminal.backend().buffer();
    let screen = terminal.backend().to_string();
    assert!(
        !screen.contains("committed reply"),
        "committed entry should not duplicate inside inline viewport:\n{screen}"
    );
    assert_eq!(buffer[(cursor.x - 2, cursor.y)].symbol(), "»");

    // An uncommitted streaming entry expands the inline viewport above the composer.
    state.push("live streaming delta", TranscriptTone::Assistant);
    let streaming_h = view::inline_desired_height(&mut state, &catalog, 42, 20, committed);
    assert!(
        streaming_h > idle_h,
        "streaming entry should expand inline viewport ({streaming_h} vs {idle_h})"
    );

    // Opening a modal picker temporarily expands inline mode to the full terminal height.
    state.open_session_files(vec![mobius::protocol::SessionFileRecord {
        origin: mobius::protocol::SessionFileOrigin::Agent,
        file: mobius::protocol::SessionFileReference {
            id: "f1".into(),
            name: "notes.md".into(),
            size: 16,
            media_type: "text/markdown".into(),
        },
        modified_at_ms: 0,
    }]);
    let modal_h = view::inline_desired_height(&mut state, &catalog, 42, 20, committed);
    assert_eq!(modal_h, 20);

    // Committing a follow-up entry with `leading_blank = true` inserts exactly one blank
    // separator row (never doubled by `Cell::append_rows`).
    let second = state.transcript.back().expect("second entry");
    let scrollback = reader::render_entry_for_scrollback(second, 42, true);
    assert_eq!(scrollback.len(), 2);
    assert!(scrollback[0].spans.is_empty());
    assert!(scrollback[1].to_string().contains("live streaming delta"));
}

#[test]
fn tab_status_tracks_turn_lifecycle_attention_and_interruption() {
    use crate::frontend::terminal_status::{AttentionKind, TabStatus};
    use mobius::protocol::{
        ApprovalCall, ExecApprovalRequestEvent, FrontendBlock, FrontendBlockRole, TurnAbortedEvent,
        TurnCompleteEvent, TurnStartedEvent,
    };

    let mut state = state();
    assert_eq!(state.tab_status(), TabStatus::Idle);

    state.handle_agent_event(
        EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: "t1".into(),
            idle: false,
            model_context_window: None,
        }),
        Vec::new(),
    );
    assert_eq!(state.tab_status(), TabStatus::Working);

    state.begin_approval(ExecApprovalRequestEvent {
        id: "a1".into(),
        turn_id: "t1".into(),
        reason: "needs shell".into(),
        calls: vec![ApprovalCall {
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: Default::default(),
            preview: Some(FrontendBlock {
                role: FrontendBlockRole::Tool,
                title: "Bash · cargo test".into(),
                ..Default::default()
            }),
        }],
    });
    assert_eq!(
        state.tab_status(),
        TabStatus::Attention {
            kind: AttentionKind::Permission,
            message: "Bash · cargo test",
        }
    );

    state.remove_approval("a1");
    assert_eq!(state.tab_status(), TabStatus::Working);

    state.handle_agent_event(
        EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: "t1".into(),
            idle: true,
        }),
        Vec::new(),
    );
    assert_eq!(state.tab_status(), TabStatus::Done);
    assert!(state.clear_turn_outcome());
    assert_eq!(state.tab_status(), TabStatus::Idle);

    state.handle_agent_event(
        EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: "t2".into(),
            idle: false,
            model_context_window: None,
        }),
        Vec::new(),
    );
    state.handle_agent_event(
        EventMsg::TurnAborted(TurnAbortedEvent {
            end_reason: None,
            idle: true,
            turn_id: "t2".into(),
            reason: "interrupted".into(),
        }),
        Vec::new(),
    );
    assert_eq!(state.tab_status(), TabStatus::Interrupted);
    assert!(state.clear_turn_outcome());
    assert_eq!(state.tab_status(), TabStatus::Idle);
}
