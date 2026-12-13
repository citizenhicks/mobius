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
    assert_eq!(row(13), "⢸ » 123456789█ ⡇");
    assert_eq!(row(14), format!("⠸{}⠇", "⠄".repeat(14)));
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
    assert_eq!(buffer[(3, 3)].symbol(), "█");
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

    assert!(terminal.backend().to_string().contains('█'));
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
                    .draw(|frame| pane.render(frame, frame.area()))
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
