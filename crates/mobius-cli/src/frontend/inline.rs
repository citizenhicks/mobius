//! Codex-style inline terminal viewport on the primary screen buffer.
//!
//! Renders the live composer, streaming tail, completion menus, and decision cards inside a
//! bottom-aligned `Viewport::Fixed` area while committing finalized transcript entries above
//! the viewport via `DECSTBM` scroll regions (`CSI 1 ; top r`) into the terminal's native
//! scrollback buffer. Mouse capture stays disabled so mobile/desktop terminals (such as Rex on
//! iOS) retain native touch scrollback, text selection, and keyboard cursor tracking.

use std::io::{self, Write};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

/// Manages an inline, bottom-aligned live viewport on the primary terminal screen.
#[derive(Debug)]
pub(super) struct InlineViewport {
    area: Rect,
    screen_size: (u16, u16),
    /// 0-based row immediately below the last committed scrollback line (`<= area.y`).
    /// When the viewport shrinks, vacated rows remain between `history_bottom` and `area.y` so
    /// subsequent commits fill them directly without baking blank gaps into scrollback.
    history_bottom: u16,
    committed_serial: u64,
    has_committed: bool,
}

impl InlineViewport {
    pub(super) fn new(cols: u16, rows: u16, initial_height: u16) -> Self {
        let width = cols.max(1);
        let screen_h = rows.max(1);
        let height = initial_height.clamp(1, screen_h);
        let y = screen_h.saturating_sub(height);
        Self {
            area: Rect::new(0, y, width, height),
            screen_size: (width, screen_h),
            history_bottom: y,
            committed_serial: 0,
            has_committed: false,
        }
    }

    #[must_use]
    pub(super) const fn area(&self) -> Rect {
        self.area
    }

    #[must_use]
    pub(super) const fn committed_serial(&self) -> u64 {
        self.committed_serial
    }

    #[must_use]
    pub(super) const fn has_committed(&self) -> bool {
        self.has_committed
    }

    pub(super) fn mark_committed(&mut self, serial: u64) {
        self.committed_serial = self.committed_serial.max(serial);
        self.has_committed = true;
    }

    /// Forces the next `sync_geometry` call to clear and repaint the inline viewport (e.g. after
    /// returning from a temporary alternate-screen sub-dialog).
    pub(super) const fn force_redraw(&mut self) {
        self.screen_size = (0, 0);
    }

    /// Synchronizes the inline viewport rectangle against the host terminal dimensions and
    /// `desired_height`, shifting scrollback upward when growing or clearing vacated rows when
    /// shrinking. Returns `true` when `Terminal::resize(self.area())` must be invoked.
    pub(super) fn sync_geometry<W: Write>(
        &mut self,
        writer: &mut W,
        cols: u16,
        rows: u16,
        desired_height: u16,
    ) -> io::Result<bool> {
        let width = cols.max(1);
        let screen_h = rows.max(1);
        let new_h = desired_height.clamp(1, screen_h);
        let new_y = screen_h.saturating_sub(new_h);
        let new_area = Rect::new(0, new_y, width, new_h);
        let screen_changed = (width, screen_h) != self.screen_size;
        if !screen_changed && new_area == self.area {
            return Ok(false);
        }

        if screen_changed {
            // Host PTY resized (e.g., mobile on-screen keyboard opened/closed): clear only from
            // the new viewport top downward so native scrollback above stays intact.
            write!(writer, "\x1b[r\x1b[{};1H\x1b[J", new_y.saturating_add(1))?;
            self.history_bottom = new_y;
        } else if new_y < self.area.y {
            // Inline viewport grew upward: only scroll committed rows that would be overlapped by
            // the taller viewport. DECSTBM requires bottom >= 2 (top < bottom).
            let old_y = self.area.y;
            let overlap = self.history_bottom.saturating_sub(new_y);
            if overlap > 0 && self.history_bottom >= 2 {
                let region_bottom = self.history_bottom;
                write!(writer, "\x1b[1;{region_bottom}r\x1b[{region_bottom};1H")?;
                for _ in 0..overlap {
                    writer.write_all(b"\r\n")?;
                }
                writer.write_all(b"\x1b[r")?;
            }
            self.history_bottom = self.history_bottom.min(new_y);
            for row in new_y..old_y {
                write!(writer, "\x1b[{};1H\x1b[2K", row.saturating_add(1))?;
            }
        } else if new_y > self.area.y {
            // Inline viewport shrank downward: erase vacated rows above the new top while leaving
            // `history_bottom` unchanged so the next commit fills those rows with zero gap.
            for row in self.area.y..new_y {
                write!(writer, "\x1b[{};1H\x1b[2K", row.saturating_add(1))?;
            }
        }

        self.area = new_area;
        self.screen_size = (width, screen_h);
        Ok(true)
    }

    /// Flushes finalized transcript lines into the primary screen scrollback immediately above the
    /// inline viewport using `DECSTBM` (`CSI 1 ; top r`). Returns `false` if the screen cannot
    /// scroll above the viewport (requiring at least 2 scrollback rows when full).
    pub(super) fn commit_lines<W: Write>(
        &mut self,
        writer: &mut W,
        lines: &[Line<'_>],
    ) -> io::Result<bool> {
        if lines.is_empty() {
            return Ok(true);
        }
        let top = self.area.y;
        let free_rows = usize::from(top.saturating_sub(self.history_bottom));
        if lines.len() > free_rows && top < 2 {
            return Ok(false);
        }
        let mut region_active = false;
        for line in lines {
            if self.history_bottom < top {
                write!(writer, "\x1b[{};1H", self.history_bottom.saturating_add(1))?;
                write_ansi_line(writer, line)?;
                self.history_bottom = self.history_bottom.saturating_add(1);
            } else {
                if !region_active {
                    write!(writer, "\x1b[1;{top}r")?;
                    region_active = true;
                }
                write!(writer, "\x1b[{top};1H\r\n")?;
                write_ansi_line(writer, line)?;
            }
        }
        if region_active {
            writer.write_all(b"\x1b[r")?;
        }
        Ok(true)
    }

    /// Clears the transient inline viewport on exit so committed scrollback stays readable and the
    /// user's shell prompt resumes immediately below the last committed line.
    pub(super) fn clear_for_exit<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let resume_row = self.history_bottom.min(self.area.y);
        write!(
            writer,
            "\x1b[r\x1b[{};1H\x1b[J",
            resume_row.saturating_add(1)
        )
    }
}

/// Writes one styled Ratatui `Line` as ANSI SGR sequences followed by a reset and clear-to-EOL.
pub(super) fn write_ansi_line<W: Write>(writer: &mut W, line: &Line<'_>) -> io::Result<()> {
    let base = line.style;
    for span in &line.spans {
        let style = base.patch(span.style);
        write_sgr(writer, style)?;
        writer.write_all(span.content.as_bytes())?;
    }
    writer.write_all(b"\x1b[0m\x1b[K")
}

fn write_sgr<W: Write>(writer: &mut W, style: Style) -> io::Result<()> {
    writer.write_all(b"\x1b[0")?;
    let mods = style.add_modifier;
    if mods.contains(Modifier::BOLD) {
        writer.write_all(b";1")?;
    }
    if mods.contains(Modifier::DIM) {
        writer.write_all(b";2")?;
    }
    if mods.contains(Modifier::ITALIC) {
        writer.write_all(b";3")?;
    }
    if mods.contains(Modifier::UNDERLINED) {
        writer.write_all(b";4")?;
    }
    if mods.contains(Modifier::REVERSED) {
        writer.write_all(b";7")?;
    }
    if mods.contains(Modifier::CROSSED_OUT) {
        writer.write_all(b";9")?;
    }
    if let Some(fg) = style.fg {
        write_color(writer, fg, false)?;
    }
    if let Some(bg) = style.bg {
        write_color(writer, bg, true)?;
    }
    writer.write_all(b"m")
}

fn write_color<W: Write>(writer: &mut W, color: Color, background: bool) -> io::Result<()> {
    let offset: u8 = if background { 10 } else { 0 };
    match color {
        Color::Reset => write!(writer, ";{}", 39 + offset),
        Color::Black => write!(writer, ";{}", 30 + offset),
        Color::Red => write!(writer, ";{}", 31 + offset),
        Color::Green => write!(writer, ";{}", 32 + offset),
        Color::Yellow => write!(writer, ";{}", 33 + offset),
        Color::Blue => write!(writer, ";{}", 34 + offset),
        Color::Magenta => write!(writer, ";{}", 35 + offset),
        Color::Cyan => write!(writer, ";{}", 36 + offset),
        Color::Gray => write!(writer, ";{}", 37 + offset),
        Color::DarkGray => write!(writer, ";{}", 90 + offset),
        Color::LightRed => write!(writer, ";{}", 91 + offset),
        Color::LightGreen => write!(writer, ";{}", 92 + offset),
        Color::LightYellow => write!(writer, ";{}", 93 + offset),
        Color::LightBlue => write!(writer, ";{}", 94 + offset),
        Color::LightMagenta => write!(writer, ";{}", 95 + offset),
        Color::LightCyan => write!(writer, ";{}", 96 + offset),
        Color::White => write!(writer, ";{}", 97 + offset),
        Color::Indexed(index) => write!(writer, ";{};5;{index}", 38 + offset),
        Color::Rgb(r, g, b) => write!(writer, ";{};2;{r};{g};{b}", 38 + offset),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;
    use ratatui::text::Span;

    fn nz(value: u16) -> NonZeroU16 {
        NonZeroU16::new(value).expect("non-zero terminal dimension")
    }

    fn screen_rows(parser: &vt100::Parser, height: u16) -> Vec<String> {
        let screen = parser.screen();
        let (_, cols) = screen.size();
        (0..height)
            .map(|row| {
                (0..cols.get())
                    .map(|col| {
                        screen.cell(row, col).map_or(" ", |cell| {
                            if cell.has_contents() {
                                cell.contents()
                            } else {
                                " "
                            }
                        })
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn inline_viewport_commits_scrollback_and_grows_upward() {
        let mut parser = vt100::Parser::new(nz(10), nz(40), 200);
        let mut viewport = InlineViewport::new(40, 10, 3);
        assert_eq!(viewport.area(), Rect::new(0, 7, 40, 3));

        // Commit two lines above the 3-row bottom viewport.
        let mut out = Vec::new();
        assert!(
            viewport
                .commit_lines(
                    &mut out,
                    &[
                        Line::from(vec![Span::styled(
                            "• First reply",
                            Style::default().fg(Color::Rgb(120, 180, 240)),
                        )]),
                        Line::from("• Second reply"),
                    ],
                )
                .expect("commit")
        );
        // Simulate composer drawn on rows 7..10 (1-based 8..10) with hardware cursor on row 9.
        write!(out, "\x1b[9;1H» hello\x1b[9;8H").expect("draw");
        parser.process(&out);

        let rows = screen_rows(&parser, 10);
        assert_eq!(rows[5], "• First reply");
        assert_eq!(rows[6], "• Second reply");
        assert_eq!(rows[8], "» hello");
        assert_eq!(parser.screen().cursor_position(), (8, 7));

        // Grow inline viewport upward from 3 rows (y=7) to 5 rows (y=5): committed replies must
        // scroll up to rows 3..5 instead of being overwritten by the taller composer/menu.
        out.clear();
        assert!(viewport.sync_geometry(&mut out, 40, 10, 5).expect("grow"));
        assert_eq!(viewport.area(), Rect::new(0, 5, 40, 5));
        write!(out, "\x1b[6;1H/help menu item").expect("menu");
        parser.process(&out);

        let rows = screen_rows(&parser, 10);
        assert_eq!(rows[3], "• First reply");
        assert_eq!(rows[4], "• Second reply");
        assert_eq!(rows[5], "/help menu item");
    }

    #[test]
    fn inline_viewport_shrinks_and_exits_without_gaps_or_ghosts() {
        let mut parser = vt100::Parser::new(nz(10), nz(40), 200);
        let mut viewport = InlineViewport::new(40, 10, 3);
        let mut out = Vec::new();
        assert!(
            viewport
                .commit_lines(
                    &mut out,
                    &[Line::from("• First reply"), Line::from("• Second reply")],
                )
                .expect("commit")
        );
        assert!(viewport.sync_geometry(&mut out, 40, 10, 5).expect("grow"));
        write!(out, "\x1b[6;1H/help menu item\x1b[9;1H» hello").expect("draw");
        parser.process(&out);

        // Shrink viewport back from 5 rows to 3 rows: vacated menu rows 5..7 must be cleared.
        out.clear();
        assert!(viewport.sync_geometry(&mut out, 40, 10, 3).expect("shrink"));
        assert_eq!(viewport.area(), Rect::new(0, 7, 40, 3));
        parser.process(&out);

        let rows = screen_rows(&parser, 10);
        assert_eq!(rows[3], "• First reply");
        assert_eq!(rows[4], "• Second reply");
        assert_eq!(rows[5], "");
        assert_eq!(rows[6], "");

        // Committing a newly finalized reply after shrinking fills directly below row 4 with zero
        // blank gap baked into scrollback.
        out.clear();
        assert!(
            viewport
                .commit_lines(&mut out, &[Line::from("• Third reply")])
                .expect("commit third")
        );
        parser.process(&out);
        let rows = screen_rows(&parser, 10);
        assert_eq!(rows[3], "• First reply");
        assert_eq!(rows[4], "• Second reply");
        assert_eq!(rows[5], "• Third reply");
        assert_eq!(rows[6], "");

        // Clean exit clears transient composer viewport and leaves cursor right below row 5.
        out.clear();
        viewport.clear_for_exit(&mut out).expect("exit");
        parser.process(&out);
        let rows = screen_rows(&parser, 10);
        assert_eq!(rows[3], "• First reply");
        assert_eq!(rows[4], "• Second reply");
        assert_eq!(rows[5], "• Third reply");
        assert_eq!(rows[8], "");
        assert_eq!(parser.screen().cursor_position(), (6, 0));
    }

    #[test]
    fn inline_viewport_handles_mobile_keyboard_resize_and_defers_full_screen_commits() {
        let mut parser = vt100::Parser::new(nz(20), nz(42), 200);
        let mut viewport = InlineViewport::new(42, 20, 4);
        assert_eq!(viewport.area(), Rect::new(0, 16, 42, 4));

        let mut out = Vec::new();
        assert!(
            viewport
                .commit_lines(&mut out, &[Line::from("• Ready before keyboard")])
                .expect("commit")
        );
        parser.process(&out);

        // Simulate Rex on-screen keyboard opening (42x20 -> 42x9) and closing (-> 42x20).
        parser.set_size(nz(9), nz(42));
        out.clear();
        assert!(
            viewport
                .sync_geometry(&mut out, 42, 9, 4)
                .expect("shrink pty")
        );
        assert_eq!(viewport.area(), Rect::new(0, 5, 42, 4));
        write!(out, "\x1b[7;1H» typing on phone\x1b[7;20H").expect("composer");
        parser.process(&out);
        assert_eq!(parser.screen().cursor_position(), (6, 19));

        parser.set_size(nz(20), nz(42));
        out.clear();
        assert!(
            viewport
                .sync_geometry(&mut out, 42, 20, 4)
                .expect("grow pty")
        );
        assert_eq!(viewport.area(), Rect::new(0, 16, 42, 4));
        parser.process(&out);

        // When screen has < 2 scrollback rows above the viewport, commit defers safely instead of
        // issuing an invalid DECSTBM 1;1r sequence.
        let mut cramped = InlineViewport::new(30, 4, 3);
        assert_eq!(cramped.area(), Rect::new(0, 1, 30, 3));
        let mut deferred = Vec::new();
        assert!(
            !cramped
                .commit_lines(&mut deferred, &[Line::from("deferred")])
                .expect("commit")
        );
        assert!(deferred.is_empty());
    }
}
