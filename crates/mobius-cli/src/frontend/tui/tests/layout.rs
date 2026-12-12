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
