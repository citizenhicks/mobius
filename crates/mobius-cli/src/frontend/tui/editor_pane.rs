//! Embedded split-pane host that runs the user's native `$EDITOR` inside a PTY.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use tempfile::TempDir;
use tokio::sync::mpsc;
use vt100::{Callbacks, MouseProtocolEncoding, MouseProtocolMode};

use crate::frontend::terminal::{terminal_line, truncate_width};
use crate::frontend::theme::{Role, current, key_legend_compact, rule_line};

/// Minimum terminal width to show the chat and editor panes side by side.
pub(super) const EDITOR_MIN_SPLIT_WIDTH: u16 = 84;

const PTY_EVENT_CAPACITY: usize = 64;
const PTY_WRITE_CAPACITY: usize = 64;
const PTY_READ_CHUNK_BYTES: usize = 8192;
const QUICK_EXIT_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) enum EditorEvent {
    Output(Vec<u8>),
    Exited(EditorExit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EditorExit {
    pub(super) success: bool,
    pub(super) exit_code: u32,
    pub(super) signal: Option<String>,
}

/// Temporary local copy of a remote gateway file, kept until the editor closes and syncs back.
pub(super) struct RemoteFileBacking {
    pub(super) temp_dir: TempDir,
    pub(super) local_path: PathBuf,
    pub(super) original_bytes: Vec<u8>,
    pub(super) write_path: Option<String>,
    pub(super) display_path: String,
}

/// Summary returned when an editor pane closes, carrying any remote backing for write-back.
pub(super) struct ClosedEditor {
    pub(super) title: String,
    pub(super) editor_name: String,
    pub(super) remote: Option<RemoteFileBacking>,
    pub(super) quick_clean_exit: bool,
    pub(super) failure: Option<String>,
}

/// Action returned by mouse interaction on the editor pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorMouseOutcome {
    /// Mouse event was outside the editor pane.
    Outside,
    /// Handled inside the editor pane (focused or forwarded to PTY).
    Handled,
    /// User clicked the `×` close button in the editor header.
    Close,
}

#[derive(Debug, PartialEq, Eq)]
struct EditorCommand {
    program: String,
    args: Vec<OsString>,
    display_name: String,
}

#[derive(Default)]
struct TerminalQueryCallbacks {
    replies: Vec<Vec<u8>>,
}

impl TerminalQueryCallbacks {
    fn take_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.replies)
    }
}

impl Callbacks for TerminalQueryCallbacks {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i2.is_some() {
            return;
        }
        let first_param = params
            .first()
            .and_then(|group| group.first())
            .copied()
            .unwrap_or(0);
        match (i1, c) {
            (None, 'n') if first_param == 6 => {
                let (row, col) = screen.cursor_position();
                self.replies.push(
                    format!("\x1b[{};{}R", row.saturating_add(1), col.saturating_add(1))
                        .into_bytes(),
                );
            }
            (None, 'n') if first_param == 5 => {
                self.replies.push(b"\x1b[0n".to_vec());
            }
            (None, 'c') if first_param == 0 => {
                self.replies.push(b"\x1b[?62;22c".to_vec());
            }
            (Some(b'>'), 'c') if first_param == 0 => {
                self.replies.push(b"\x1b[>1;10;0c".to_vec());
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _screen: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            [b"10", b"?"] => {
                self.replies
                    .push(b"\x1b]10;rgb:d8d8/dede/e9e9\x1b\\".to_vec());
            }
            [b"11", b"?"] => {
                self.replies
                    .push(b"\x1b]11;rgb:2e2e/3434/4040\x1b\\".to_vec());
            }
            _ => {}
        }
    }
}

/// Active `$EDITOR` session rendered inside Mobius CLI's right-hand split pane.
pub(super) struct EditorPane {
    pub(super) focused: bool,
    pub(super) area: Rect,
    content_area: Rect,
    close_button: Rect,
    size: (u16, u16),
    title: String,
    subtitle: String,
    editor_name: String,
    remote: Option<RemoteFileBacking>,
    started_at: Instant,
    saw_alt_screen: bool,
    canvas_bg: Option<Color>,
    pending_resize: bool,
    parser: vt100::Parser<TerminalQueryCallbacks>,
    master: Box<dyn MasterPty + Send>,
    writer: SyncSender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    events: mpsc::Receiver<EditorEvent>,
    exited: bool,
}

pub(super) enum EditorSource {
    Local {
        file_path: PathBuf,
        working_dir: Option<PathBuf>,
        subtitle: String,
    },
    Remote(RemoteFileBacking),
}

pub(super) struct OpenEditorRequest {
    pub(super) source: EditorSource,
    pub(super) title: String,
    pub(super) line: Option<u32>,
    pub(super) column: Option<u32>,
    pub(super) initial_size: (u16, u16),
}

impl EditorPane {
    /// Spawns `$EDITOR` (or `$VISUAL`) in a fresh PTY sized to `request.initial_size`.
    pub(super) fn spawn(request: OpenEditorRequest) -> Result<Self, String> {
        let editor_env = std::env::var("EDITOR").ok();
        let visual_env = std::env::var("VISUAL").ok();
        let file_path = match &request.source {
            EditorSource::Local { file_path, .. } => file_path.as_path(),
            EditorSource::Remote(backing) => backing.local_path.as_path(),
        };
        let command = parse_editor_command(
            editor_env.as_deref(),
            visual_env.as_deref(),
            file_path,
            request.line,
            request.column,
        )?;
        Self::spawn_with_command(command, request)
    }

    #[cfg(test)]
    pub(super) fn spawn_for_test(
        program: &str,
        args: &[&str],
        request: OpenEditorRequest,
    ) -> Result<Self, String> {
        let display_name = Path::new(program)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(program)
            .to_owned();
        let command = EditorCommand {
            program: program.to_owned(),
            args: args.iter().map(OsString::from).collect(),
            display_name,
        };
        Self::spawn_with_command(command, request)
    }

    fn spawn_with_command(
        command: EditorCommand,
        request: OpenEditorRequest,
    ) -> Result<Self, String> {
        let rows = request.initial_size.0.max(1);
        let cols = request.initial_size.1.max(1);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| {
                format!(
                    "Could not open terminal for {}: {error}",
                    command.display_name
                )
            })?;

        let mut cmd = CommandBuilder::new(&command.program);
        for arg in &command.args {
            cmd.arg(arg);
        }
        let (file_path, working_dir) = match &request.source {
            EditorSource::Local {
                file_path,
                working_dir,
                ..
            } => (file_path.as_path(), working_dir.as_deref()),
            EditorSource::Remote(backing) => {
                (backing.local_path.as_path(), Some(backing.temp_dir.path()))
            }
        };
        if let Some(dir) = working_dir.filter(|dir| dir.is_dir()) {
            cmd.cwd(dir);
        } else if let Some(parent) = file_path.parent().filter(|dir| dir.is_dir()) {
            cmd.cwd(parent);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|error| format!("Could not start {}: {error}", command.display_name))?;
        // Close the parent's slave handle immediately so reading master yields EOF on child exit.
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|error| {
            let _ignored = child.kill();
            format!(
                "Could not attach reader to {}: {error}",
                command.display_name
            )
        })?;
        let mut pty_writer = pair.master.take_writer().map_err(|error| {
            let _ignored = child.kill();
            format!(
                "Could not attach input to {}: {error}",
                command.display_name
            )
        })?;

        let (write_tx, write_rx) = sync_channel::<Vec<u8>>(PTY_WRITE_CAPACITY);
        std::thread::Builder::new()
            .name("mobius-editor-write".into())
            .spawn(move || {
                for bytes in write_rx {
                    if pty_writer.write_all(&bytes).is_err() || pty_writer.flush().is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| {
                let _ignored = child.kill();
                format!("Could not start editor input worker: {error}")
            })?;

        let (event_tx, event_rx) = mpsc::channel(PTY_EVENT_CAPACITY);
        std::thread::Builder::new()
            .name("mobius-editor-pty".into())
            .spawn(move || {
                let mut buffer = [0_u8; PTY_READ_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if let Some(slice) = buffer.get(..count)
                                && event_tx
                                    .blocking_send(EditorEvent::Output(slice.to_vec()))
                                    .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                let exit = match child.wait() {
                    Ok(status) => EditorExit {
                        success: status.success(),
                        exit_code: status.exit_code(),
                        signal: status.signal().map(str::to_owned),
                    },
                    Err(_) => EditorExit {
                        success: false,
                        exit_code: 1,
                        signal: None,
                    },
                };
                let _discarded = event_tx.blocking_send(EditorEvent::Exited(exit));
            })
            .map_err(|error| format!("Could not start editor reader worker: {error}"))?;

        let nz_rows = NonZeroU16::new(rows).unwrap_or(vt100::Parser::DEFAULT_ROWS);
        let nz_cols = NonZeroU16::new(cols).unwrap_or(vt100::Parser::DEFAULT_COLS);
        let parser = vt100::Parser::new_with_callbacks(
            nz_rows,
            nz_cols,
            0,
            TerminalQueryCallbacks::default(),
        );
        let (subtitle, remote) = match request.source {
            EditorSource::Local { subtitle, .. } => (subtitle, None),
            EditorSource::Remote(backing) => (String::new(), Some(backing)),
        };

        Ok(Self {
            focused: true,
            area: Rect::default(),
            content_area: Rect::default(),
            close_button: Rect::default(),
            size: (rows, cols),
            title: request.title,
            subtitle,
            editor_name: command.display_name,
            remote,
            started_at: Instant::now(),
            saw_alt_screen: false,
            canvas_bg: None,
            pending_resize: false,
            parser,
            master: pair.master,
            writer: write_tx,
            killer,
            events: event_rx,
            exited: false,
        })
    }

    /// Receives the next PTY output chunk or exit notice. Cancel-safe for `tokio::select!`.
    pub(super) async fn next_event(&mut self) -> Option<EditorEvent> {
        self.events.recv().await
    }

    /// Drains any immediately queued PTY output chunks in one frame, returning an exit if seen.
    pub(super) fn drain_queued_output(&mut self) -> Option<EditorExit> {
        for _ in 0..32 {
            match self.events.try_recv() {
                Ok(EditorEvent::Output(bytes)) => self.process_output(&bytes),
                Ok(EditorEvent::Exited(exit)) => return Some(exit),
                Err(_) => break,
            }
        }
        None
    }

    /// Feeds raw PTY bytes into the VT100 emulator and replies to any terminal queries.
    pub(super) fn process_output(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.pending_resize = false;
        }
        self.parser.process(bytes);
        if self.parser.screen().alternate_screen() {
            self.saw_alt_screen = true;
        }
        for reply in self.parser.callbacks_mut().take_replies() {
            self.send_bytes(reply);
        }
    }

    /// Handles a key event while the editor pane has focus.
    pub(super) fn handle_key(&self, key: KeyEvent) {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }
        let application_cursor = self.parser.screen().application_cursor();
        if let Some(bytes) = encode_key(key, application_cursor) {
            self.send_bytes(bytes);
        }
    }

    /// Forwards pasted text into the editor, wrapping in bracketed paste markers when requested.
    pub(super) fn handle_paste(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = if self.parser.screen().bracketed_paste() {
            let mut framed = Vec::with_capacity(text.len() + 12);
            framed.extend_from_slice(b"\x1b[200~");
            framed.extend_from_slice(text.as_bytes());
            framed.extend_from_slice(b"\x1b[201~");
            framed
        } else {
            text.replace('\n', "\r").into_bytes()
        };
        self.send_bytes(bytes);
    }

    /// Handles a mouse event relative to the rendered pane bounds.
    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) -> EditorMouseOutcome {
        let pos = (mouse.column, mouse.row).into();
        if !self.area.contains(pos) {
            return EditorMouseOutcome::Outside;
        }
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.close_button.contains(pos)
        {
            return EditorMouseOutcome::Close;
        }
        if matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right | MouseButton::Middle)
        ) {
            self.focused = true;
        }
        if self.content_area.contains(pos) {
            let screen = self.parser.screen();
            if let Some(bytes) = encode_mouse(
                mouse,
                self.content_area,
                screen.mouse_protocol_mode(),
                screen.mouse_protocol_encoding(),
                screen.application_cursor(),
            ) {
                self.send_bytes(bytes);
            }
        }
        EditorMouseOutcome::Handled
    }

    /// Consumes the pane after the child exited naturally, classifying failures and quick exits.
    pub(super) fn finish_exit(mut self, exit: EditorExit) -> ClosedEditor {
        self.exited = true;
        let failure = if exit.success {
            None
        } else {
            let detail = self.last_visible_line();
            let reason = if let Some(signal) = exit.signal {
                format!("{} terminated by {signal}", self.editor_name)
            } else {
                format!("{} exited with status {}", self.editor_name, exit.exit_code)
            };
            Some(if detail.is_empty() {
                reason
            } else {
                format!("{reason}: {detail}")
            })
        };
        let quick_clean_exit =
            exit.success && !self.saw_alt_screen && self.started_at.elapsed() < QUICK_EXIT_WINDOW;
        ClosedEditor {
            title: std::mem::take(&mut self.title),
            editor_name: std::mem::take(&mut self.editor_name),
            remote: self.remote.take(),
            quick_clean_exit,
            failure,
        }
    }

    /// Force-closes the pane (e.g. clicking `×`), terminating the child cleanly without blocking.
    pub(super) fn close_now(mut self) -> ClosedEditor {
        if !self.exited {
            let _ignored = self.killer.kill();
            self.exited = true;
        }
        ClosedEditor {
            title: std::mem::take(&mut self.title),
            editor_name: std::mem::take(&mut self.editor_name),
            remote: self.remote.take(),
            quick_clean_exit: false,
            failure: None,
        }
    }

    /// Draws the editor pane header, live VT100 buffer, and footer legend into `area`.
    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        self.area = area;
        self.close_button = Rect::default();
        self.content_area = Rect::default();
        let theme = current();
        frame.render_widget(Block::default().style(theme.style(Role::Canvas)), area);
        if area.width < 6 || area.height < 4 {
            return;
        }

        let [header_area, rule_area, content_area, footer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);

        self.render_header(frame, header_area);
        frame.render_widget(Paragraph::new(rule_line(rule_area.width)), rule_area);
        self.content_area = content_area;
        if !self.pending_resize {
            self.canvas_bg = dominant_canvas_bg(self.parser.screen(), content_area);
        }
        self.sync_size(content_area.height, content_area.width);
        self.render_screen(frame, content_area);
        self.render_footer(frame, footer_area);
    }

    fn render_header(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let theme = current();
        let tab_style = if self.focused {
            theme.selection_bar()
        } else {
            theme.selection_bar_unfocused()
        };
        let width = usize::from(area.width);
        let max_title = width.saturating_sub(6).max(1);
        let title = truncate_width(&self.title, max_title);
        let prefix = format!(" {title}  ");
        let close_text = "× ";
        let prefix_width = Line::from(prefix.as_str()).width();
        let close_width = Line::from(close_text).width();
        let close_x = area
            .x
            .saturating_add(u16::try_from(prefix_width).unwrap_or(u16::MAX));
        self.close_button = Rect::new(
            close_x,
            area.y,
            u16::try_from(close_width)
                .unwrap_or(2)
                .min(area.right().saturating_sub(close_x)),
            1,
        );

        let mut spans = vec![
            Span::styled(prefix, tab_style),
            Span::styled(close_text, tab_style),
        ];
        let mut used = prefix_width.saturating_add(close_width);

        let remote_tag = match &self.remote {
            Some(backing) if backing.write_path.is_some() => " remote · ",
            Some(_) => " remote (read-only) · ",
            None => " ",
        };
        let badge = format!(" {} ", self.editor_name);
        let badge_width = Line::from(badge.as_str()).width();
        let remaining_for_sub = width.saturating_sub(used).saturating_sub(badge_width);
        let subtitle = self
            .remote
            .as_ref()
            .map_or(self.subtitle.as_str(), |backing| {
                backing.display_path.as_str()
            });
        if remaining_for_sub > remote_tag.len() + 2 {
            let path_budget = remaining_for_sub.saturating_sub(remote_tag.len());
            let sub = truncate_width(subtitle, path_budget);
            let sub_width = Line::from(sub.as_str()).width();
            spans.push(Span::styled(remote_tag, theme.style(Role::Muted)));
            spans.push(Span::styled(sub, theme.style(Role::Muted)));
            used = used
                .saturating_add(Line::from(remote_tag).width())
                .saturating_add(sub_width);
        }
        if used.saturating_add(badge_width) <= width {
            let gap = width.saturating_sub(used.saturating_add(badge_width));
            if gap > 0 {
                spans.push(Span::raw(" ".repeat(gap)));
            }
            spans.push(Span::styled(badge, theme.style(Role::Muted)));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let items: &[(&str, &str)] = match (self.focused, self.remote.as_ref()) {
            (true, Some(backing)) if backing.write_path.is_some() => &[
                ("Ctrl+]", "chat"),
                ("F6", "switch"),
                ("×", "close"),
                ("remote", "syncs on exit"),
            ],
            (true, Some(_)) => &[
                ("Ctrl+]", "chat"),
                ("F6", "switch"),
                ("×", "close"),
                ("remote", "read-only"),
            ],
            (true, None) => &[("Ctrl+]", "chat"), ("F6", "switch"), ("click ×", "close")],
            (false, _) => &[
                ("Ctrl+]", "focus editor"),
                ("click", "focus"),
                ("×", "close"),
            ],
        };
        let mut line = key_legend_compact(items);
        line.spans.insert(0, Span::raw(" "));
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_screen(&self, frame: &mut Frame<'_>, area: Rect) {
        render_vt_screen(
            self.parser.screen(),
            area,
            self.focused,
            self.canvas_bg,
            frame.buffer_mut(),
        );
    }

    fn sync_size(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if self.size == (rows, cols) {
            return;
        }
        self.size = (rows, cols);
        self.pending_resize = true;
        if let (Some(nz_rows), Some(nz_cols)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
            self.parser.set_size(nz_rows, nz_cols);
        }
        let _ignored = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    fn send_bytes(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ignored = self.writer.try_send(bytes);
        }
    }

    fn last_visible_line(&self) -> String {
        let (rows, cols) = self.size;
        self.parser
            .screen()
            .rows(0, cols)
            .take(usize::from(rows))
            .map(|row| terminal_line(row.trim()))
            .filter(|row| !row.is_empty())
            .last()
            .map_or_default(|line| truncate_width(&line, 96))
    }
}

impl Drop for EditorPane {
    fn drop(&mut self) {
        if !self.exited {
            let _ignored = self.killer.kill();
            self.exited = true;
        }
    }
}

/// Whether `key` toggles keyboard focus between the chat pane and the editor pane.
///
/// Legacy Unix terminals emit `0x1d` for `Ctrl+]`, which crossterm decodes as `Ctrl+5`, while
/// enhanced keyboard protocols (CSI-u / Kitty) report `Ctrl+]`.
pub(super) fn is_focus_toggle_key(key: KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        && (key.code == KeyCode::F(6)
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char(']' | '5' | '\x1d'))))
}

/// Estimates initial editor PTY dimensions from the terminal window size.
pub(super) fn initial_editor_size(terminal_size: (u16, u16)) -> (u16, u16) {
    let (width, height) = terminal_size;
    let cols = if width >= EDITOR_MIN_SPLIT_WIDTH {
        width.saturating_sub(1) / 2
    } else {
        width
    };
    let rows = height.saturating_sub(3);
    (rows.max(1), cols.max(1))
}

/// Detects a solid background color painted across a strict majority of non-inverse cells.
///
/// `xterm-256color` advertises `bce`, while `vt100` resets scrolled/inserted/resized cells to
/// `Color::Default`. Carrying the dominant canvas background onto empty default cells keeps
/// opaque editors (such as Neovim's default colorscheme) visually uniform without affecting
/// transparent editors whose majority background is `Color::Default`.
fn dominant_canvas_bg(screen: &vt100::Screen, area: Rect) -> Option<Color> {
    let mut candidate = vt100::Color::Default;
    let mut balance: usize = 0;
    let mut total: usize = 0;

    for row in 0..area.height {
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.inverse() || cell.is_wide_continuation() {
                continue;
            }
            total += 1;
            let bg = cell.bgcolor();
            if balance == 0 {
                candidate = bg;
                balance = 1;
            } else if bg == candidate {
                balance += 1;
            } else {
                balance -= 1;
            }
        }
    }

    if total == 0 || candidate == vt100::Color::Default {
        return None;
    }

    let mut matches: usize = 0;
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if !cell.inverse() && !cell.is_wide_continuation() && cell.bgcolor() == candidate {
                matches += 1;
            }
        }
    }

    (matches > total / 2).then(|| map_vt_color(candidate))
}

fn render_vt_screen(
    screen: &vt100::Screen,
    area: Rect,
    focused: bool,
    canvas_bg: Option<Color>,
    buffer: &mut ratatui::buffer::Buffer,
) {
    let (cursor_row, cursor_col) = screen.cursor_position();
    let show_cursor = focused && !screen.hide_cursor();
    for row in 0..area.height {
        for col in 0..area.width {
            let x = area.x.saturating_add(col);
            let y = area.y.saturating_add(row);
            let Some(target) = buffer.cell_mut((x, y)) else {
                continue;
            };
            let Some(vt_cell) = screen.cell(row, col) else {
                target.reset();
                if let Some(bg) = canvas_bg {
                    target.set_bg(bg);
                }
                continue;
            };
            if vt_cell.is_wide_continuation() {
                target.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
                continue;
            }
            let symbol = if vt_cell.has_contents() {
                vt_cell.contents()
            } else {
                " "
            };
            let mut style = vt_cell_style(vt_cell, canvas_bg);
            if show_cursor && row == cursor_row && col == cursor_col {
                style = if vt_cell.inverse() {
                    style.remove_modifier(Modifier::REVERSED)
                } else {
                    style.add_modifier(Modifier::REVERSED)
                };
            }
            target.reset();
            target.set_symbol(symbol);
            target.set_style(style);
        }
    }
}

fn vt_cell_style(cell: &vt100::Cell, canvas_bg: Option<Color>) -> Style {
    let bg = match cell.bgcolor() {
        vt100::Color::Default if !cell.has_contents() && !cell.inverse() => {
            canvas_bg.unwrap_or(Color::Reset)
        }
        other => map_vt_color(other),
    };
    let mut style = Style::new().fg(map_vt_color(cell.fgcolor())).bg(bg);
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.dim() {
        style = style.add_modifier(Modifier::DIM);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

const fn map_vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    }
}

fn parse_editor_command(
    editor_env: Option<&str>,
    visual_env: Option<&str>,
    file_path: &Path,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<EditorCommand, String> {
    let raw = editor_env
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| visual_env.map(str::trim).filter(|value| !value.is_empty()))
        .ok_or_else(|| {
            "No editor configured · set $EDITOR (e.g. nvim, vim, nano, hx)".to_owned()
        })?;
    let mut tokens = shlex::split(raw)
        .ok_or_else(|| format!("Invalid $EDITOR command: {}", terminal_line(raw)))?;
    if tokens.is_empty() {
        return Err("No editor configured · set $EDITOR (e.g. nvim, vim, nano, hx)".into());
    }
    let program = tokens.remove(0);
    let mut args: Vec<OsString> = tokens.into_iter().map(OsString::from).collect();
    let display_name = Path::new(&program)
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| !name.is_empty())
        .map_or_else(|| terminal_line(&program), terminal_line);
    let stem = Path::new(&program)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or(&program)
        .to_ascii_lowercase();

    match stem.as_str() {
        "vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "less" | "view" | "joe"
        | "micro" | "pico" | "mg" | "jed" => {
            if let Some(line) = line {
                args.push(OsString::from(format!("+{line}")));
            }
            args.push(file_path.as_os_str().to_os_string());
        }
        "hx" | "helix" => {
            let mut target = file_path.as_os_str().to_os_string();
            if let Some(line) = line {
                target.push(format!(":{line}"));
                if let Some(column) = column {
                    target.push(format!(":{column}"));
                }
            }
            args.push(target);
        }
        "kak" => {
            if let Some(line) = line {
                let flag =
                    column.map_or_else(|| format!("+{line}"), |column| format!("+{line}:{column}"));
                args.push(OsString::from(flag));
            }
            args.push(file_path.as_os_str().to_os_string());
        }
        "code" | "code-insiders" | "cursor" | "zed" => {
            if let Some(line) = line {
                args.push(OsString::from("--goto"));
                let mut target = file_path.as_os_str().to_os_string();
                target.push(format!(":{line}"));
                if let Some(column) = column {
                    target.push(format!(":{column}"));
                }
                args.push(target);
            } else {
                args.push(file_path.as_os_str().to_os_string());
            }
        }
        _ => {
            args.push(file_path.as_os_str().to_os_string());
        }
    }

    Ok(EditorCommand {
        program,
        args,
        display_name,
    })
}

fn xterm_modifier_param(modifiers: KeyModifiers) -> u8 {
    1 + u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 4 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
}

fn encode_csi_cursor(letter: char, modifiers: KeyModifiers, application_cursor: bool) -> Vec<u8> {
    let modifier = xterm_modifier_param(modifiers);
    if modifier > 1 {
        format!("\x1b[1;{modifier}{letter}").into_bytes()
    } else if application_cursor {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

fn encode_tilde_key(code: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let modifier = xterm_modifier_param(modifiers);
    if modifier > 1 {
        format!("\x1b[{code};{modifier}~").into_bytes()
    } else {
        format!("\x1b[{code}~").into_bytes()
    }
}

fn encode_function_key(number: u8, modifiers: KeyModifiers) -> Option<Vec<u8>> {
    let modifier = xterm_modifier_param(modifiers);
    match number {
        1..=4 => {
            let letter = match number {
                1 => 'P',
                2 => 'Q',
                3 => 'R',
                _ => 'S',
            };
            Some(if modifier > 1 {
                format!("\x1b[1;{modifier}{letter}").into_bytes()
            } else {
                format!("\x1bO{letter}").into_bytes()
            })
        }
        5 => Some(encode_tilde_key(15, modifiers)),
        6 => Some(encode_tilde_key(17, modifiers)),
        7 => Some(encode_tilde_key(18, modifiers)),
        8 => Some(encode_tilde_key(19, modifiers)),
        9 => Some(encode_tilde_key(20, modifiers)),
        10 => Some(encode_tilde_key(21, modifiers)),
        11 => Some(encode_tilde_key(23, modifiers)),
        12 => Some(encode_tilde_key(24, modifiers)),
        _ => None,
    }
}

fn encode_key(key: KeyEvent, application_cursor: bool) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(character) => {
            let mut bytes = Vec::with_capacity(5);
            if alt {
                bytes.push(0x1b);
            }
            if ctrl {
                let control_byte = match character {
                    '@' | ' ' | '2' => Some(0x00),
                    'a'..='z' => u8::try_from(character).ok().map(|b| b - b'a' + 1),
                    'A'..='Z' => u8::try_from(character).ok().map(|b| b - b'A' + 1),
                    '[' | '3' => Some(0x1b),
                    '\\' | '4' => Some(0x1c),
                    ']' | '5' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '/' | '7' => Some(0x1f),
                    '?' | '8' => Some(0x7f),
                    _ => None,
                };
                if let Some(byte) = control_byte {
                    bytes.push(byte);
                    return Some(bytes);
                }
            }
            let mut utf8 = [0_u8; 4];
            bytes.extend_from_slice(character.encode_utf8(&mut utf8).as_bytes());
            Some(bytes)
        }
        KeyCode::Enter => Some(if alt { vec![0x1b, b'\r'] } else { vec![b'\r'] }),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => Some(if alt {
            vec![0x1b, 0x7f]
        } else if ctrl {
            vec![0x08]
        } else {
            vec![0x7f]
        }),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(encode_csi_cursor('A', key.modifiers, application_cursor)),
        KeyCode::Down => Some(encode_csi_cursor('B', key.modifiers, application_cursor)),
        KeyCode::Right => Some(encode_csi_cursor('C', key.modifiers, application_cursor)),
        KeyCode::Left => Some(encode_csi_cursor('D', key.modifiers, application_cursor)),
        KeyCode::Home => Some(encode_csi_cursor('H', key.modifiers, application_cursor)),
        KeyCode::End => Some(encode_csi_cursor('F', key.modifiers, application_cursor)),
        KeyCode::Insert => Some(encode_tilde_key(2, key.modifiers)),
        KeyCode::Delete => Some(encode_tilde_key(3, key.modifiers)),
        KeyCode::PageUp => Some(encode_tilde_key(5, key.modifiers)),
        KeyCode::PageDown => Some(encode_tilde_key(6, key.modifiers)),
        KeyCode::F(number) => encode_function_key(number, key.modifiers),
        _ => None,
    }
}

fn encode_mouse(
    mouse: MouseEvent,
    content_area: Rect,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    if mode == MouseProtocolMode::None {
        return match mouse.kind {
            MouseEventKind::ScrollUp => {
                Some(encode_csi_cursor('A', KeyModifiers::NONE, application_cursor).repeat(3))
            }
            MouseEventKind::ScrollDown => {
                Some(encode_csi_cursor('B', KeyModifiers::NONE, application_cursor).repeat(3))
            }
            _ => None,
        };
    }

    let col = mouse
        .column
        .saturating_sub(content_area.x)
        .saturating_add(1);
    let row = mouse.row.saturating_sub(content_area.y).saturating_add(1);
    let (base_code, released) = match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => (0_u8, false),
        MouseEventKind::Down(MouseButton::Middle) => (1_u8, false),
        MouseEventKind::Down(MouseButton::Right) => (2_u8, false),
        MouseEventKind::Up(MouseButton::Left) if mode != MouseProtocolMode::Press => (0_u8, true),
        MouseEventKind::Up(MouseButton::Middle) if mode != MouseProtocolMode::Press => (1_u8, true),
        MouseEventKind::Up(MouseButton::Right) if mode != MouseProtocolMode::Press => (2_u8, true),
        MouseEventKind::Drag(button)
            if matches!(
                mode,
                MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion
            ) =>
        {
            let b = match button {
                MouseButton::Left => 0_u8,
                MouseButton::Middle => 1_u8,
                MouseButton::Right => 2_u8,
            };
            (32 + b, false)
        }
        MouseEventKind::Moved if mode == MouseProtocolMode::AnyMotion => (35_u8, false),
        MouseEventKind::ScrollUp => (64_u8, false),
        MouseEventKind::ScrollDown => (65_u8, false),
        _ => return None,
    };

    let modifier_bits = 4 * u8::from(mouse.modifiers.contains(KeyModifiers::SHIFT))
        + 8 * u8::from(mouse.modifiers.contains(KeyModifiers::ALT))
        + 16 * u8::from(mouse.modifiers.contains(KeyModifiers::CONTROL));
    let button = base_code + modifier_bits;

    match encoding {
        MouseProtocolEncoding::Sgr => {
            let suffix = if released { 'm' } else { 'M' };
            Some(format!("\x1b[<{button};{col};{row}{suffix}").into_bytes())
        }
        MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => {
            let cb = if released { 3 + modifier_bits } else { button };
            let col_byte = u8::try_from(col.min(223)).ok()?.saturating_add(32);
            let row_byte = u8::try_from(row.min(223)).ok()?.saturating_add(32);
            Some(vec![
                0x1b,
                b'[',
                b'M',
                cb.saturating_add(32),
                col_byte,
                row_byte,
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn resolves_editor_before_visual_and_applies_line_arguments() {
        let path = Path::new("/tmp/notes.md");
        let nvim = parse_editor_command(
            Some("nvim -u NONE"),
            Some("code --wait"),
            path,
            Some(42),
            Some(7),
        )
        .expect("nvim command");
        assert_eq!(nvim.program, "nvim");
        assert_eq!(nvim.display_name, "nvim");
        assert_eq!(
            nvim.args,
            vec![
                OsString::from("-u"),
                OsString::from("NONE"),
                OsString::from("+42"),
                OsString::from("/tmp/notes.md"),
            ]
        );

        let helix =
            parse_editor_command(None, Some("/opt/homebrew/bin/hx"), path, Some(10), Some(3))
                .expect("helix fallback");
        assert_eq!(helix.display_name, "hx");
        assert_eq!(helix.args, vec![OsString::from("/tmp/notes.md:10:3")]);

        let custom = parse_editor_command(Some("my-custom-editor"), None, path, Some(5), None)
            .expect("custom editor");
        assert_eq!(custom.args, vec![OsString::from("/tmp/notes.md")]);

        assert!(parse_editor_command(None, None, path, None, None).is_err());
        assert!(parse_editor_command(Some("nvim 'unterminated"), None, path, None, None).is_err());
    }

    #[test]
    fn encodes_keys_mouse_and_vt100_queries() {
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
                false
            ),
            Some(vec![0x18])
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false),
            Some(vec![0x1b])
        );
        assert!(is_focus_toggle_key(KeyEvent::new(
            KeyCode::Char(']'),
            KeyModifiers::CONTROL
        )));
        assert!(is_focus_toggle_key(KeyEvent::new(
            KeyCode::Char('5'),
            KeyModifiers::CONTROL
        )));
        assert!(is_focus_toggle_key(KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE
        )));
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('6'), KeyModifiers::CONTROL),
                false
            ),
            Some(vec![0x1e])
        );
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
                false
            ),
            Some(vec![0x1f])
        );

        let area = Rect::new(40, 2, 40, 20);
        assert_eq!(
            encode_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 45,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                },
                area,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                false,
            ),
            Some(b"\x1b[<0;6;4M".to_vec())
        );

        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
            TerminalQueryCallbacks::default(),
        );
        parser.process(b"\x1b[3;5H\x1b[6n\x1b]11;?\x07");
        let replies = parser.callbacks_mut().take_replies();
        assert_eq!(
            replies,
            vec![
                b"\x1b[3;5R".to_vec(),
                b"\x1b]11;rgb:2e2e/3434/4040\x1b\\".to_vec()
            ]
        );
    }

    #[test]
    fn renders_homogeneous_canvas_bg_across_erased_scrolled_and_resized_cells() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(6).unwrap(),
            NonZeroU16::new(20).unwrap(),
            0,
            TerminalQueryCallbacks::default(),
        );
        // Simulate Neovim 0.10+ painting its default #14161b backdrop with EL (\x1b[K),
        // followed by a non-BCE scroll-up (\x1b[S) and insert-line (\x1b[L) plus a wider resize.
        parser.process(
            b"\x1b[?1049h\x1b[H\
              \x1b[38;2;224;226;234m\x1b[48;2;20;22;27m# Title\x1b[K\r\n\
              Body line\x1b[K\r\n\
              ~\x1b[K\r\n\
              ~\x1b[K\r\n\
              ~\x1b[K\r\n\
              \x1b[48;2;79;82;88mstatusline\x1b[K",
        );
        let initial_area = Rect::new(0, 0, 20, 6);
        let canvas_bg = dominant_canvas_bg(parser.screen(), initial_area);
        assert_eq!(canvas_bg, Some(Color::Rgb(20, 22, 27)));

        // Non-BCE scroll-up and resize introduce empty Color::Default cells in vt100.
        parser.process(b"\x1b[1;5r\x1b[1S\x1b[2;1H\x1b[1L");
        parser.set_size(NonZeroU16::new(7).unwrap(), NonZeroU16::new(28).unwrap());
        let resized_area = Rect::new(0, 0, 28, 7);
        let mut buffer = ratatui::buffer::Buffer::empty(resized_area);
        render_vt_screen(parser.screen(), resized_area, false, canvas_bg, &mut buffer);

        let expected_bg = Color::Rgb(20, 22, 27);
        let status_bg = Color::Rgb(79, 82, 88);
        for y in 0..resized_area.height {
            for x in 0..resized_area.width {
                let cell = &buffer[(x, y)];
                let bg = cell.bg;
                assert!(
                    bg == expected_bg || (y == 5 && x < 20 && bg == status_bg),
                    "expected homogeneous editor background at ({x}, {y}), got {bg:?}"
                );
            }
        }
    }

    #[test]
    fn preserves_transparent_editor_background_when_default_dominates() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(6).unwrap(),
            NonZeroU16::new(20).unwrap(),
            0,
            TerminalQueryCallbacks::default(),
        );
        // Simulate vim / transparent Neovim: default bg on content, solid colored statusline.
        parser.process(
            b"\x1b[?1049h\x1b[H# Title\x1b[K\r\n~\x1b[K\r\n~\x1b[K\r\n~\x1b[K\r\n~\x1b[K\r\n\
              \x1b[48;2;79;82;88mstatusline\x1b[K",
        );
        let area = Rect::new(0, 0, 20, 6);
        let canvas_bg = dominant_canvas_bg(parser.screen(), area);
        assert_eq!(canvas_bg, None);

        let mut buffer = ratatui::buffer::Buffer::empty(area);
        render_vt_screen(parser.screen(), area, false, canvas_bg, &mut buffer);
        assert_eq!(buffer[(15, 0)].bg, Color::Reset);
        assert_eq!(buffer[(10, 2)].bg, Color::Reset);
        assert_eq!(buffer[(0, 5)].bg, Color::Rgb(79, 82, 88));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_pty_renders_output_handles_input_and_recovers_from_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("demo.md");
        std::fs::write(&file, "hello from file\n").expect("write");

        let ok_cmd = EditorCommand {
            program: "/bin/sh".into(),
            args: vec![
                OsString::from("-c"),
                OsString::from("cat \"$1\"; read -r line; printf 'got:%s\\n' \"$line\""),
                OsString::from("sh"),
                file.as_os_str().to_os_string(),
            ],
            display_name: "sh".into(),
        };
        let mut pane = EditorPane::spawn_with_command(
            ok_cmd,
            OpenEditorRequest {
                source: EditorSource::Local {
                    file_path: file.clone(),
                    working_dir: Some(dir.path().to_path_buf()),
                    subtitle: "demo.md".into(),
                },
                title: "demo.md".into(),
                line: None,
                column: None,
                initial_size: (12, 48),
            },
        )
        .expect("spawn sh");

        let mut sent_reply = false;
        let exit = loop {
            match tokio::time::timeout(Duration::from_secs(5), pane.next_event())
                .await
                .expect("pty timeout")
            {
                Some(EditorEvent::Output(bytes)) => {
                    pane.process_output(&bytes);
                    if !sent_reply && pane.parser.screen().contents().contains("hello from file") {
                        sent_reply = true;
                        for ch in "edited".chars() {
                            pane.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
                        }
                        pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    }
                }
                Some(EditorEvent::Exited(exit)) => break exit,
                None => panic!("editor channel closed before exit"),
            }
        };
        assert!(exit.success);
        let mut terminal = Terminal::new(TestBackend::new(48, 12)).expect("terminal");
        terminal
            .draw(|frame| pane.render(frame, frame.area()))
            .expect("render");
        let rendered = terminal.backend().to_string();
        assert!(rendered.contains("demo.md"));
        assert!(rendered.contains("hello from file"));
        assert!(rendered.contains("got:edited"));
        let closed = pane.finish_exit(exit);
        assert!(closed.failure.is_none());

        // Non-zero exit produces a clear failure message with captured output.
        let fail_cmd = EditorCommand {
            program: "/bin/sh".into(),
            args: vec![
                OsString::from("-c"),
                OsString::from("echo 'boom error'; exit 7"),
            ],
            display_name: "broken-editor".into(),
        };
        let mut failing = EditorPane::spawn_with_command(
            fail_cmd,
            OpenEditorRequest {
                source: EditorSource::Local {
                    file_path: file.clone(),
                    working_dir: Some(dir.path().to_path_buf()),
                    subtitle: "demo.md".into(),
                },
                title: "demo.md".into(),
                line: None,
                column: None,
                initial_size: (10, 48),
            },
        )
        .expect("spawn failing sh");
        let fail_exit = loop {
            match tokio::time::timeout(Duration::from_secs(5), failing.next_event())
                .await
                .expect("failing timeout")
            {
                Some(EditorEvent::Output(bytes)) => failing.process_output(&bytes),
                Some(EditorEvent::Exited(exit)) => break exit,
                None => panic!("channel closed"),
            }
        };
        let closed = failing.finish_exit(fail_exit);
        let message = closed.failure.expect("expected failure message");
        assert!(message.contains("broken-editor exited with status 7"));
        assert!(message.contains("boom error"));

        // Non-existent editor binary fails gracefully before opening a pane.
        let missing = EditorCommand {
            program: "/nonexistent/mobius-missing-editor-binary".into(),
            args: vec![file.as_os_str().to_os_string()],
            display_name: "mobius-missing-editor-binary".into(),
        };
        assert!(
            EditorPane::spawn_with_command(
                missing,
                OpenEditorRequest {
                    source: EditorSource::Local {
                        file_path: file,
                        working_dir: Some(dir.path().to_path_buf()),
                        subtitle: "demo.md".into(),
                    },
                    title: "demo.md".into(),
                    line: None,
                    column: None,
                    initial_size: (10, 48),
                },
            )
            .is_err()
        );
    }
}
