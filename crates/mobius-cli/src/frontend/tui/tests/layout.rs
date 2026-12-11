use super::support::*;
use super::*;

#[test]
fn composer_leaves_a_cell_between_the_draft_and_each_border() {
    let mut state = state();
    // Exactly fills the 12-column inner area without wrapping the cursor.
    state.insert_text("123456789");
    let mut terminal = Terminal::new(TestBackend::new(16, 16)).expect("terminal");
    terminal
        .draw(|frame| view::render(frame, &mut state, &default_catalog()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let row = |y| (0..16).map(|x| buffer[(x, y)].symbol()).collect::<String>();
    assert_eq!(row(11), "⢸              ⡇");
    assert_eq!(row(12), "⢸ » 123456789█ ⡇");
    assert_eq!(row(13), "⢸              ⡇");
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
