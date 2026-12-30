use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Once, OnceLock};
use std::thread::ThreadId;

use mobius::protocol::FrontendWidget;
use mobius::{Error, Result};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{Hide, Show};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::text::{Line, Span};
use tokio::sync::{Mutex, mpsc};

pub(super) fn exit_key(key: ratatui::crossterm::event::KeyEvent) -> bool {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))
}

const MAX_INPUT_BATCH: usize = 64;
const INPUT_CHANNEL_CAPACITY: usize = 256;
static ACTIVE_GUARD_OWNER: StdMutex<Option<(ThreadId, usize, bool)>> = StdMutex::new(None);
static PANIC_HOOK: Once = Once::new();
static SCREEN_MODE: AtomicU8 = AtomicU8::new(0);
/// Terminal input cap for gateway and provider endpoint fields.
pub(super) const MAX_ENDPOINT_BYTES: usize = 4 * 1024;

/// Whether interactive chat renders in the alternate screen buffer or inline in the primary buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ScreenMode {
    #[default]
    Alternate,
    Inline,
}

/// Resolves the screen mode from the CLI `--no-alt-screen` flag, `MOBIUS_ALT_SCREEN`, and
/// terminal multiplexer environment (matching Codex's Zellij inline default).
pub(super) fn resolve_screen_mode(
    no_alt_screen: bool,
    env_alt_screen: Option<&str>,
    in_zellij: bool,
) -> ScreenMode {
    if no_alt_screen {
        return ScreenMode::Inline;
    }
    match env_alt_screen.map(|value| value.trim().to_ascii_lowercase()) {
        Some(ref value) if matches!(value.as_str(), "never" | "0" | "false" | "off") => {
            ScreenMode::Inline
        }
        Some(ref value) if matches!(value.as_str(), "always" | "1" | "true" | "on") => {
            ScreenMode::Alternate
        }
        _ if in_zellij => ScreenMode::Inline,
        _ => ScreenMode::Alternate,
    }
}

/// Configures the process-wide screen mode for interactive chat sessions.
pub fn configure_screen_mode(no_alt_screen: bool) {
    let env_value = std::env::var("MOBIUS_ALT_SCREEN").ok();
    let in_zellij = std::env::var_os("ZELLIJ").is_some();
    let mode = resolve_screen_mode(no_alt_screen, env_value.as_deref(), in_zellij);
    SCREEN_MODE.store(
        match mode {
            ScreenMode::Alternate => 0,
            ScreenMode::Inline => 1,
        },
        Ordering::Release,
    );
}

pub(super) fn screen_mode() -> ScreenMode {
    if SCREEN_MODE.load(Ordering::Acquire) == 1 {
        ScreenMode::Inline
    } else {
        ScreenMode::Alternate
    }
}

/// Returns the terminal text.
pub fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|&character| terminal_character(character))
        .collect()
}

fn terminal_character(character: char) -> bool {
    matches!(character, '\n' | '\t') || !character.is_control()
}

pub(super) const MAX_ENTRY_BYTES: usize = 40_000;
pub(super) const CONTRIBUTED_WIDGET_BYTES: usize = 32 * 1024;

pub(super) fn bounded_widget(mut item: Arc<FrontendWidget>, limit: usize) -> Arc<FrontendWidget> {
    if item.text.len() > limit || !item.text.chars().all(terminal_character) {
        let text = &mut Arc::make_mut(&mut item).text;
        text.retain(terminal_character);
        truncate_display_text(text, limit);
    }
    item
}

pub(super) fn bounded_terminal_text(value: &str, limit: usize) -> String {
    let mut value = terminal_text(value);
    truncate_display_text(&mut value, limit);
    value
}

pub(super) fn truncate_display_text(value: &mut String, limit: usize) {
    if value.len() > limit {
        truncate_bytes(value, limit);
        value.push_str("\n[display truncated]");
    }
}

/// Terminal text flattened onto one line: newlines and tabs become spaces.
pub(super) fn terminal_line(value: &str) -> String {
    terminal_text(value).replace(['\n', '\t'], " ")
}

/// A compact elapsed time: `42s`, `3m 07s` or `2h 05m`.
pub(super) fn elapsed_label(elapsed: std::time::Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3_600, seconds / 60 % 60)
    }
}

/// Current wall-clock time as Unix seconds (matching checkpoint `created_at`/`updated_at`).
pub(super) fn now_unix_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A compact relative age (`5s ago`, `12m ago`, `4h ago`, `2d ago`, `1y ago`) from Unix seconds.
pub(super) fn relative_time(timestamp_secs: i64, now_secs: i64) -> String {
    let delta_secs = now_secs.saturating_sub(timestamp_secs).max(0);
    if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3_600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3_600)
    } else if delta_secs < 86_400 * 365 {
        format!("{}d ago", delta_secs / 86_400)
    } else {
        format!("{}y ago", delta_secs / (86_400 * 365))
    }
}

/// Compact local message timestamp matching the Apple clients: `HH:mm`, `Mon, HH:mm`,
/// or `Apr 12, HH:mm`.
pub(super) fn compact_timestamp(recorded_at_ms: i64) -> Option<String> {
    compact_timestamp_at(recorded_at_ms, &chrono::Local::now())
}

pub(super) fn compact_timestamp_at<Tz: chrono::TimeZone>(
    recorded_at_ms: i64,
    now: &chrono::DateTime<Tz>,
) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    if recorded_at_ms <= 0 {
        return None;
    }
    let at =
        chrono::DateTime::from_timestamp_millis(recorded_at_ms)?.with_timezone(&now.timezone());
    let format = match (now.date_naive() - at.date_naive()).num_days() {
        0 => "%H:%M",
        1..=6 => "%a, %H:%M",
        _ => "%b %-d, %H:%M",
    };
    Some(at.format(format).to_string())
}

/// Replaces a leading `$HOME` prefix (or its canonical path) with `~` for compact display.
pub(super) fn shorten_home(path: &str) -> String {
    let clean = terminal_line(path);
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        if let Some(shortened) = strip_home_prefix(&clean, &home) {
            return shortened;
        }
        if let Ok(canonical) = std::fs::canonicalize(&home)
            && let Some(canonical_str) = canonical.to_str()
            && canonical_str != home
            && let Some(shortened) = strip_home_prefix(&clean, canonical_str)
        {
            return shortened;
        }
    }
    clean
}

fn strip_home_prefix(path: &str, home: &str) -> Option<String> {
    if path == home {
        return Some("~".into());
    }
    path.strip_prefix(home)
        .filter(|rest| rest.starts_with('/'))
        .map(|rest| format!("~{rest}"))
}

/// Whether a session is a disposable empty chat with no title, messages, runs, pins, or activity.
pub(super) fn is_pristine_empty(session: &mobius_gateway::wire::SessionRecord) -> bool {
    session.title.is_none()
        && session.first_user_message.is_none()
        && session.execution_stats.run_count == 0
        && !session.pinned
        && !session_needs_you(session)
        && session.activity.state == mobius_gateway::wire::SessionActivityState::Idle
}

/// Truncates `value` to at most `width` terminal display columns, appending `…` if clipped.
pub(super) fn truncate_width(value: &str, width: usize) -> String {
    if Line::from(value).width() <= width {
        return value.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut clipped = String::new();
    let mut used = 0;
    let content_width = width.saturating_sub(1);
    for character in value.chars() {
        let mut buf = [0_u8; 4];
        let character_width = Line::from(&*character.encode_utf8(&mut buf)).width();
        if used + character_width > content_width {
            break;
        }
        clipped.push(character);
        used += character_width;
    }
    clipped.push('…');
    clipped
}

/// Single-line display title for a session record.
pub(super) fn session_title(session: &mobius_gateway::wire::SessionRecord) -> String {
    if let Some(title) = session
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return terminal_line(title);
    }
    if let Some(first) = session
        .first_user_message
        .as_deref()
        .and_then(|message| message.lines().find(|line| !line.trim().is_empty()))
    {
        return terminal_line(first.trim());
    }
    let short: String = session.session_id.chars().take(8).collect();
    format!("chat {short}")
}

/// Whether a session currently requires user attention (approval or pending questions).
pub(super) const fn session_needs_you(session: &mobius_gateway::wire::SessionRecord) -> bool {
    matches!(
        session.activity.state,
        mobius_gateway::wire::SessionActivityState::AwaitingApproval
    ) || session.activity.attention > 0
}

pub(super) fn borrow_line<'a>(line: &'a Line<'_>) -> Line<'a> {
    Line {
        style: line.style,
        alignment: line.alignment,
        spans: line
            .spans
            .iter()
            .map(|span| Span::styled(span.content.as_ref(), span.style))
            .collect(),
    }
}

/// The alternate-screen terminal every full-screen view draws on.
pub(super) type Screen = Terminal<CrosstermBackend<io::Stdout>>;

/// Clear and redraw the full viewport without querying the cursor while input is being read.
pub(super) fn redraw_screen(terminal: &mut Screen) -> Result<()> {
    terminal.resize(terminal.size()?.into())?;
    Ok(())
}

/// Opens a full-screen view without mouse capture, so the terminal keeps native text selection.
pub(super) fn open_screen() -> Result<(TerminalGuard, Screen)> {
    let mut guard = TerminalGuard::alternate()?;
    guard.set_mouse_capture(false)?;
    Ok((guard, Terminal::new(CrosstermBackend::new(io::stdout()))?))
}

fn input_receiver() -> &'static Mutex<mpsc::Receiver<Result<Event>>> {
    static RECEIVER: OnceLock<Mutex<mpsc::Receiver<Result<Event>>>> = OnceLock::new();
    RECEIVER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel(INPUT_CHANNEL_CAPACITY);
        if let Err(error) = std::thread::Builder::new()
            .name("mobius-tty-input".into())
            .spawn(move || {
                loop {
                    let next = event::read().map_err(Error::from);
                    if sender.blocking_send(next).is_err() {
                        break;
                    }
                }
            })
        {
            drop(error);
        }
        Mutex::new(receiver)
    })
}

/// Waits for the next terminal event and drains any immediately queued burst, up to one bounded
/// batch. Cancel-safe for use inside `tokio::select!`.
pub(super) async fn next_input_batch() -> Vec<Result<Event>> {
    let mut receiver = input_receiver().lock().await;
    let Some(first) = receiver.recv().await else {
        return vec![Err(Error::Stopped("terminal input closed".into()))];
    };
    let mut batch = Vec::with_capacity(1);
    batch.push(first);
    while batch.len() < MAX_INPUT_BATCH {
        match receiver.try_recv() {
            Ok(event) => batch.push(event),
            Err(_) => break,
        }
    }
    batch
}

fn register_guard_owner(alternate: bool) {
    if let Ok(mut slot) = ACTIVE_GUARD_OWNER.lock() {
        let current = std::thread::current().id();
        match slot.as_mut() {
            Some((owner, depth, alt)) if *owner == current => {
                *depth += 1;
                *alt |= alternate;
            }
            _ => *slot = Some((current, 1, alternate)),
        }
    }
}

fn unregister_guard_owner() {
    if let Ok(mut slot) = ACTIVE_GUARD_OWNER.lock()
        && let Some((_, depth, _)) = slot.as_mut()
    {
        *depth = depth.saturating_sub(1);
        if *depth == 0 {
            *slot = None;
        }
    }
}

fn active_guard_restore_mode() -> Option<bool> {
    ACTIVE_GUARD_OWNER.try_lock().ok().and_then(|slot| {
        slot.and_then(|(owner, depth, alternate)| {
            (depth > 0 && owner == std::thread::current().id()).then_some(alternate)
        })
    })
}

fn restore_terminal(alternate: bool, disable_mouse: bool) -> io::Result<()> {
    execute!(
        io::stdout(),
        Print("\x1b[r"),
        Print(super::terminal_status::CLEAR_SEQUENCES),
        Show,
        DisableBracketedPaste
    )?;
    if disable_mouse {
        execute!(io::stdout(), DisableMouseCapture)?;
    }
    if alternate {
        execute!(io::stdout(), LeaveAlternateScreen)?;
    }
    Ok(())
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(alternate) = active_guard_restore_mode() {
                drop(disable_raw_mode());
                drop(restore_terminal(alternate, true));
            }
            previous(info);
        }));
    });
}

pub(super) struct TerminalGuard {
    alternate: bool,
    mouse_capture: bool,
}

impl TerminalGuard {
    pub(super) fn alternate() -> Result<Self> {
        Self::enter(true)
    }

    /// Enters raw mode on the primary terminal buffer without alternate screen or mouse capture,
    /// preserving native scrollback, touch scrolling, and text selection.
    pub(super) fn inline() -> Result<Self> {
        Self::enter(false)
    }

    fn enter(alternate: bool) -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        register_guard_owner(alternate);
        let guard = Self {
            alternate,
            mouse_capture: alternate,
        };
        let initial_status = super::terminal_status::initial_sequences();
        if alternate {
            execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableMouseCapture,
                EnableBracketedPaste,
                Hide,
                Print(initial_status)
            )?;
        } else {
            execute!(io::stdout(), EnableBracketedPaste, Print(initial_status))?;
        }
        Ok(guard)
    }

    pub(super) fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
        if !self.alternate || self.mouse_capture == enabled {
            return Ok(());
        }
        if enabled {
            execute!(io::stdout(), EnableMouseCapture)?;
        } else {
            execute!(io::stdout(), DisableMouseCapture)?;
        }
        self.mouse_capture = enabled;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    #[expect(
        clippy::print_stderr,
        reason = "drop cannot return an error, and stderr is the only place left to report a failed terminal restore"
    )]
    fn drop(&mut self) {
        unregister_guard_owner();
        if let Err(error) = disable_raw_mode() {
            eprintln!("could not leave terminal raw mode: {error}");
        }
        if let Err(error) = restore_terminal(self.alternate, self.alternate) {
            eprintln!("could not restore the terminal screen: {error}");
        }
    }
}

pub(super) fn masked_credential(value: &str, limit: usize) -> String {
    let count = value.chars().count();
    let mut masked = "•".repeat(count.min(limit));
    if count > limit {
        masked.push('…');
    }
    masked
}

pub(super) fn render_dialog(frame: &mut ratatui::Frame<'_>, title: &str, lines: Vec<Line<'_>>) {
    use super::theme::{Role, current, panel};
    use ratatui::widgets::{Paragraph, Wrap};
    let content = Paragraph::new(lines)
        .block(panel(title.trim(), true))
        .style(current().style(Role::Canvas))
        .wrap(Wrap { trim: false });
    frame.render_widget(content, frame.area());
}

pub(super) fn page_canvas(frame: &mut ratatui::Frame<'_>, max_width: u16) -> ratatui::layout::Rect {
    use super::theme::{Role, current};
    let area = frame.area();
    frame.render_widget(
        ratatui::widgets::Block::default().style(current().style(Role::Canvas)),
        area,
    );

    let width = area.width.min(max_width);
    ratatui::layout::Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y,
        width,
        area.height,
    )
}

/// Appends printable single-line text up to a UTF-8 byte bound; returns whether text was rejected.
pub(super) fn append_text(target: &mut String, text: &str, limit: usize) -> bool {
    append_bounded(target, text, limit, false)
}

/// Appends printable text, plus newlines and tabs when `multiline`, up to a UTF-8 byte bound;
/// returns whether text was rejected.
pub(super) fn append_bounded(
    target: &mut String,
    text: &str,
    limit: usize,
    multiline: bool,
) -> bool {
    for character in text.chars().filter(|character| {
        (multiline && matches!(character, '\n' | '\t')) || !character.is_control()
    }) {
        if target.len() + character.len_utf8() > limit {
            return true;
        }
        target.push(character);
    }
    false
}

/// One bounded text input; it drops control characters other than newlines in multiline input.
pub(super) struct TextForm {
    pub(super) value: String,
    pub(super) limit: usize,
    pub(super) multiline: bool,
    pub(super) error: Option<String>,
}

impl TextForm {
    pub(super) fn new(value: impl Into<String>, limit: usize) -> Self {
        Self {
            value: value.into(),
            limit,
            multiline: false,
            error: None,
        }
    }

    pub(super) fn multiline(value: impl Into<String>, limit: usize) -> Self {
        Self {
            value: value.into(),
            limit,
            multiline: true,
            error: None,
        }
    }

    /// Edit one bounded field; Enter accepts it and Escape cancels.
    pub(super) fn input(&mut self, event: Event) -> Option<bool> {
        use ratatui::crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
        match event {
            Event::Paste(text) => self.push(&text),
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                match key.code {
                    KeyCode::Esc => return Some(false),
                    KeyCode::Enter => return Some(true),
                    KeyCode::Backspace => self.backspace(),
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.value.clear();
                    }
                    KeyCode::Char(c) => self.push(&c.to_string()),
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    pub(super) fn push(&mut self, value: &str) {
        self.error = append_bounded(&mut self.value, value, self.limit, self.multiline)
            .then(|| format!("input is limited to {} bytes", self.limit));
    }

    pub(super) fn backspace(&mut self) {
        self.value.pop();
        self.error = None;
    }
}

pub(super) fn truncate_bytes(value: &mut String, limit: usize) {
    value.truncate(value.floor_char_boundary(limit));
}

/// Counts supplement the session state, which already reports a pending approval.
pub(super) fn chat_indicators(activity: &mobius_gateway::wire::SessionActivity) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (label, count) in [
        ("pending questions", activity.attention),
        ("running commands", activity.running_commands),
    ] {
        if count > 0 {
            #[expect(clippy::expect_used, reason = "fmt::Write for String is infallible")]
            write!(text, " · {label} {count}").expect("writing to String");
        }
    }
    text
}

pub(super) fn choice_row(
    lines: &mut Vec<Line<'static>>,
    index: usize,
    label: &str,
    description: &str,
    selected: bool,
) {
    use super::terminal_text;
    use super::theme::{CHEVRON, Role, current};
    let theme = current();
    let title_style = if selected {
        theme.selection_bar()
    } else {
        theme.style(Role::Text)
    };
    let detail_style = if selected {
        theme.selection_bar_muted()
    } else {
        theme.style(Role::Muted)
    };
    lines.push(Line::styled(
        format!(
            "{} {}. {}",
            if selected { CHEVRON } else { " " },
            index + 1,
            terminal_text(label)
        ),
        title_style,
    ));
    lines.push(Line::styled(
        format!("     {}", terminal_text(description)),
        detail_style,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_timestamp_matches_mobius_apple_format() {
        use chrono::TimeZone;
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 10, 25, 18, 0, 0)
            .unwrap();
        let at = |y, m, d| {
            chrono::Utc
                .with_ymd_and_hms(y, m, d, 8, 21, 0)
                .unwrap()
                .timestamp_millis()
        };
        assert_eq!(
            compact_timestamp_at(at(2026, 10, 25), &now),
            Some("08:21".into())
        );
        assert_eq!(
            compact_timestamp_at(at(2026, 10, 22), &now),
            Some("Thu, 08:21".into())
        );
        assert_eq!(
            compact_timestamp_at(at(2026, 10, 5), &now),
            Some("Oct 5, 08:21".into())
        );
        assert_eq!(compact_timestamp_at(0, &now), None);
    }

    #[test]
    fn bounded_input_preserves_utf8_and_filters_control_characters() {
        let mut text = String::new();
        assert!(!append_text(&mut text, "a\n\t", 4));
        assert!(append_text(&mut text, "€z", 4));
        assert_eq!(text, "a€");
        let mut text = String::new();
        assert!(!append_bounded(&mut text, "a\n\t\u{7}", 8, true));
        assert_eq!(text, "a\n\t");
        assert_eq!(masked_credential(&text, 1), "•…");
    }

    #[test]
    fn panic_restore_only_applies_to_guard_owning_thread() {
        register_guard_owner(true);
        assert_eq!(
            active_guard_restore_mode(),
            Some(true),
            "owning thread should restore terminal on panic"
        );
        let background = std::thread::spawn(active_guard_restore_mode)
            .join()
            .expect("background thread join");
        assert!(
            background.is_none(),
            "background thread panic must not tear down the active TUI terminal"
        );
        unregister_guard_owner();
        assert!(
            active_guard_restore_mode().is_none(),
            "released guard should no longer trigger panic restore"
        );
    }

    #[test]
    fn screen_mode_respects_flag_env_override_and_zellij_auto_detection() {
        assert_eq!(resolve_screen_mode(true, None, false), ScreenMode::Inline);
        assert_eq!(
            resolve_screen_mode(true, Some("always"), false),
            ScreenMode::Inline
        );
        assert_eq!(
            resolve_screen_mode(false, Some("never"), false),
            ScreenMode::Inline
        );
        assert_eq!(
            resolve_screen_mode(false, Some("always"), true),
            ScreenMode::Alternate
        );
        assert_eq!(
            resolve_screen_mode(false, Some("auto"), true),
            ScreenMode::Inline
        );
        assert_eq!(
            resolve_screen_mode(false, None, false),
            ScreenMode::Alternate
        );
    }

    #[test]
    fn relative_time_formats_unix_seconds_compactly() {
        let now = 1_800_000_000;
        assert_eq!(relative_time(now - 5, now), "5s ago");
        assert_eq!(relative_time(now - 44, now), "44s ago");
        assert_eq!(relative_time(now - 180, now), "3m ago");
        assert_eq!(relative_time(now - 4 * 3_600, now), "4h ago");
        assert_eq!(relative_time(now - 26 * 86_400, now), "26d ago");
        assert_eq!(relative_time(now + 10, now), "0s ago");
    }
}
