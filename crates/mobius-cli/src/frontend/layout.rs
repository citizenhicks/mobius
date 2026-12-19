//! Content-driven, priority-ordered viewport allocation shared across `mobius-cli` screens.
//!
//! Screens measure their actual rendered content (`Line` counts, wrapped paragraph heights, and
//! `Block::inner` chrome overhead) and grant space in priority order through [`VerticalBudget`]
//! instead of branching on hardcoded terminal dimensions.

use std::borrow::Cow;
use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::terminal::borrow_line;

/// Allocates a vertical viewport across `N` top-to-bottom bands in caller-defined priority order.
///
/// Higher-priority bands claim rows from `remaining` first; lower-priority bands receive whatever
/// fits (down to `0` when the viewport is full), without hardcoded screen-size breakpoints.
#[derive(Debug)]
pub(super) struct VerticalBudget<const N: usize> {
    remaining: u16,
    heights: [u16; N],
}

impl<const N: usize> VerticalBudget<N> {
    pub(super) const fn new(total: u16) -> Self {
        Self {
            remaining: total,
            heights: [0; N],
        }
    }

    pub(super) const fn remaining(&self) -> u16 {
        self.remaining
    }

    pub(super) fn granted(&self, slot: usize) -> u16 {
        self.heights.get(slot).copied().unwrap_or(0)
    }

    /// Grants up to `rows` to `slot` from the remaining budget, returning how many were granted.
    pub(super) fn grant(&mut self, slot: usize, rows: u16) -> u16 {
        let taken = rows.min(self.remaining);
        if let Some(target) = self.heights.get_mut(slot) {
            *target = target.saturating_add(taken);
            self.remaining = self.remaining.saturating_sub(taken);
            taken
        } else {
            0
        }
    }

    /// Grants `rows` to `slot` only when the full amount fits in the remaining budget.
    pub(super) fn grant_all(&mut self, slot: usize, rows: u16) -> bool {
        if rows == 0 {
            return true;
        }
        if self.remaining >= rows {
            self.grant(slot, rows);
            true
        } else {
            false
        }
    }

    /// Gives every remaining row to `slot`.
    pub(super) fn fill(&mut self, slot: usize) -> u16 {
        self.grant(slot, self.remaining)
    }

    /// Reduces `slot` down to at most `max_rows`, returning any freed rows to `remaining`.
    pub(super) fn shrink(&mut self, slot: usize, max_rows: u16) {
        if let Some(target) = self.heights.get_mut(slot)
            && *target > max_rows
        {
            let freed = *target - max_rows;
            *target = max_rows;
            self.remaining = self.remaining.saturating_add(freed);
        }
    }

    /// Slices `area` top-to-bottom into `N` rectangles matching the granted heights.
    pub(super) fn split(self, area: Rect) -> [Rect; N] {
        Layout::vertical(self.heights.map(Constraint::Length)).areas(area)
    }
}

/// Measures the exact vertical border and padding rows consumed by `block` via `Block::inner`.
pub(super) fn block_vertical_overhead(block: &Block<'_>) -> u16 {
    let sample = Rect::new(0, 0, u16::MAX, u16::MAX);
    sample.height.saturating_sub(block.inner(sample).height)
}

/// Minimum rows required for a bordered panel to show at least one interior line.
pub(super) fn panel_min_height() -> u16 {
    block_vertical_overhead(&Block::bordered()).saturating_add(1)
}

pub(super) fn line_count(lines: &[Line<'_>]) -> u16 {
    u16::try_from(lines.len()).unwrap_or(u16::MAX)
}

pub(super) fn line_width(line: &Line<'_>) -> u16 {
    u16::try_from(line.width()).unwrap_or(u16::MAX)
}

/// Measures how many terminal rows `lines` occupy when wrapped to `width`.
pub(super) fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> u16 {
    if lines.is_empty() {
        return 0;
    }
    let borrowed: Vec<Line<'_>> = lines.iter().map(borrow_line).collect();
    let count = Paragraph::new(borrowed)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1));
    u16::try_from(count).unwrap_or(u16::MAX)
}

/// Applies symmetric horizontal padding `inset` only when `content_min_width` still fits inside.
pub(super) fn horizontal_inset(area: Rect, inset: u16, content_min_width: u16) -> Rect {
    let total_inset = inset.saturating_mul(2);
    if area.width >= content_min_width.saturating_add(total_inset) {
        Rect::new(
            area.x.saturating_add(inset),
            area.y,
            area.width.saturating_sub(total_inset),
            area.height,
        )
    } else {
        area
    }
}

/// Display column width of `text` in terminal cells.
pub(super) fn display_width(text: &str) -> u16 {
    u16::try_from(Line::from(text).width()).unwrap_or(u16::MAX)
}

fn char_display_width(character: char) -> u16 {
    let mut buf = [0_u8; 4];
    display_width(character.encode_utf8(&mut buf))
}

/// Visual wrapping and hardware cursor coordinates computed from one shared text pass.
///
/// Rendering from `rows` and placing the terminal cursor from `(cursor_row, cursor_col)` keeps
/// visible glyphs and the hardware cursor (`DECTCEM` + `CUP`) aligned cell-for-cell without
/// injecting synthetic cursor glyphs into the text.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct WrappedInput {
    pub(super) rows: Vec<Range<usize>>,
    pub(super) cursor_row: u16,
    pub(super) cursor_col: u16,
}

impl WrappedInput {
    pub(super) fn line_count(&self) -> u16 {
        u16::try_from(self.rows.len()).unwrap_or(u16::MAX).max(1)
    }
}

/// Wraps `text` to `width` terminal columns and computes the exact `(row, col)` of `cursor_byte`.
pub(super) fn wrap_input(text: &str, cursor_byte: usize, width: u16) -> WrappedInput {
    let max_width = width.max(1);
    let cursor = text.floor_char_boundary(cursor_byte.min(text.len()));
    let mut rows = Vec::new();
    let mut cursor_row = 0_u16;
    let mut cursor_col = 0_u16;
    let mut cursor_placed = false;

    let mut line_start = 0_usize;
    loop {
        let rel_end = text
            .get(line_start..)
            .and_then(|rest| rest.find('\n'))
            .unwrap_or_else(|| text.len().saturating_sub(line_start));
        let line_end = line_start + rel_end;
        let first_visual = rows.len();
        wrap_logical_line(text, line_start, line_end, max_width, &mut rows);

        if !cursor_placed && cursor >= line_start && cursor <= line_end {
            let (row, col) = locate_cursor_in_logical_line(
                text,
                cursor,
                line_end,
                max_width,
                first_visual,
                &mut rows,
            );
            cursor_row = row;
            cursor_col = col;
            cursor_placed = true;
        }

        if line_end == text.len() {
            break;
        }
        line_start = line_end + 1;
    }

    WrappedInput {
        rows,
        cursor_row,
        cursor_col,
    }
}

fn wrap_logical_line(
    text: &str,
    line_start: usize,
    line_end: usize,
    max_width: u16,
    rows: &mut Vec<Range<usize>>,
) {
    let slice = text.get(line_start..line_end).unwrap_or("");
    if slice.is_empty() {
        rows.push(line_start..line_start);
        return;
    }

    let mut row_start = line_start;
    let mut row_width = 0_u16;
    let mut last_break: Option<usize> = None;

    for (rel_idx, ch) in slice.char_indices() {
        let abs_idx = line_start + rel_idx;
        let ch_w = char_display_width(ch);
        if row_width > 0 && row_width.saturating_add(ch_w) > max_width {
            if let Some(break_at) = last_break
                && break_at > row_start
            {
                rows.push(row_start..break_at);
                row_start = break_at;
                row_width = display_width(text.get(row_start..abs_idx).unwrap_or(""));
                last_break = None;
                // If the trailing word fragment itself still overflows, hard-break at `abs_idx`.
                if row_width > 0 && row_width.saturating_add(ch_w) > max_width {
                    rows.push(row_start..abs_idx);
                    row_start = abs_idx;
                    row_width = 0;
                }
            } else {
                rows.push(row_start..abs_idx);
                row_start = abs_idx;
                row_width = 0;
                last_break = None;
            }
        }
        row_width = row_width.saturating_add(ch_w);
        if ch.is_whitespace() {
            last_break = Some(abs_idx + ch.len_utf8());
        }
    }

    rows.push(row_start..line_end);
}

fn locate_cursor_in_logical_line(
    text: &str,
    cursor: usize,
    line_end: usize,
    max_width: u16,
    first_visual: usize,
    rows: &mut Vec<Range<usize>>,
) -> (u16, u16) {
    for (index, range) in rows.iter().enumerate().skip(first_visual) {
        if cursor >= range.start && cursor < range.end {
            let prefix = text.get(range.start..cursor).unwrap_or("");
            let col = display_width(prefix).min(max_width.saturating_sub(1));
            return (u16::try_from(index).unwrap_or(u16::MAX), col);
        }
    }
    let last_index = rows.len().saturating_sub(1);
    let last_start = rows.get(last_index).map_or(line_end, |range| range.start);
    let prefix = text.get(last_start..cursor).unwrap_or("");
    let col = display_width(prefix);
    if col >= max_width {
        rows.push(line_end..line_end);
        let next_row = u16::try_from(rows.len().saturating_sub(1)).unwrap_or(u16::MAX);
        (next_row, 0)
    } else {
        (u16::try_from(last_index).unwrap_or(u16::MAX), col)
    }
}

/// Renders a pre-wrapped editable input into `area`, scrolling vertically to keep the cursor row
/// visible, and positions the real hardware cursor when `show_cursor` is true.
pub(super) fn render_wrapped_input(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    wrapped: &WrappedInput,
    style: Style,
    show_cursor: bool,
) {
    if area.is_empty() {
        return;
    }
    let scroll = wrapped
        .cursor_row
        .saturating_sub(area.height.saturating_sub(1));
    let start = usize::from(scroll);
    let visible = usize::from(area.height);
    let lines: Vec<Line<'_>> = wrapped
        .rows
        .iter()
        .skip(start)
        .take(visible)
        .map(|range| Line::styled(text.get(range.start..range.end).unwrap_or(""), style))
        .collect();
    frame.render_widget(Paragraph::new(lines).style(style), area);
    if show_cursor {
        let y = area
            .y
            .saturating_add(wrapped.cursor_row.saturating_sub(scroll))
            .min(area.bottom().saturating_sub(1));
        let x = area
            .x
            .saturating_add(wrapped.cursor_col.min(area.width.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, y));
    }
}

/// Positions the hardware cursor on a single-line input inside `area` at `(row_offset, col_offset)`.
pub(super) fn set_line_cursor(frame: &mut Frame<'_>, area: Rect, row_offset: u16, col_offset: u16) {
    if area.is_empty() || row_offset >= area.height {
        return;
    }
    let x = area
        .x
        .saturating_add(col_offset.min(area.width.saturating_sub(1)));
    let y = area.y.saturating_add(row_offset);
    frame.set_cursor_position(Position::new(x, y));
}

/// Returns the trailing slice of `text` that fits within `max_cols` (leaving room for a trailing
/// hardware cursor cell when non-empty) and its display width.
pub(super) fn visible_input_tail(text: &str, max_cols: u16) -> (&str, u16) {
    let limit = max_cols.saturating_sub(1);
    let total = display_width(text);
    if total <= limit || max_cols <= 1 {
        return (text, total.min(max_cols.saturating_sub(1)));
    }
    let mut width = 0_u16;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let ch_w = char_display_width(ch);
        if width.saturating_add(ch_w) > limit {
            break;
        }
        width = width.saturating_add(ch_w);
        start = idx;
    }
    (text.get(start..).unwrap_or(""), width)
}

/// Renders a single-line text input (or `placeholder` when empty) inside `area`, scrolling
/// horizontally to keep the trailing cursor visible and setting the hardware cursor when focused.
pub(super) fn render_single_line_input(
    frame: &mut Frame<'_>,
    area: Rect,
    value: &str,
    placeholder: &str,
    text_style: Style,
    placeholder_style: Style,
    show_cursor: bool,
) {
    if area.is_empty() {
        return;
    }
    let (rendered, style, cursor_col) = if value.is_empty() {
        (placeholder, placeholder_style, 0)
    } else {
        let (visible, col) = visible_input_tail(value, area.width);
        (visible, text_style, col)
    };
    frame.render_widget(Paragraph::new(Line::styled(rendered, style)), area);
    if show_cursor {
        set_line_cursor(frame, area, 0, cursor_col);
    }
}

/// Positions the hardware cursor at the end of `target_line` inside a wrapped, scrolled
/// `Paragraph` (`lines`) rendered into `area` at `scroll`.
pub(super) fn set_paragraph_line_end_cursor(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[Line<'_>],
    target_line: usize,
    scroll: u16,
) {
    if area.is_empty() {
        return;
    }
    let Some(target) = lines.get(target_line) else {
        return;
    };
    let before = lines.get(..target_line).unwrap_or(&[]);
    let prefix_rows = wrapped_line_count(before, area.width);
    let plain: Cow<'_, str> = match target.spans.as_slice() {
        [] => Cow::Borrowed(""),
        [only] => Cow::Borrowed(only.content.as_ref()),
        spans => {
            let total = spans.iter().map(|span| span.content.len()).sum();
            let mut joined = String::with_capacity(total);
            for span in spans {
                joined.push_str(span.content.as_ref());
            }
            Cow::Owned(joined)
        }
    };
    let wrapped = wrap_input(&plain, plain.len(), area.width);
    let row = prefix_rows.saturating_add(wrapped.cursor_row);
    if let Some(visible_row) = row.checked_sub(scroll)
        && visible_row < area.height
    {
        set_line_cursor(frame, area, visible_row, wrapped.cursor_col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_budget_grants_by_priority_without_overflow() {
        let mut budget = VerticalBudget::<3>::new(4);
        assert_eq!(budget.grant(1, 1), 1);
        assert_eq!(budget.grant(0, 1), 1);
        assert_eq!(budget.grant(2, 1), 1);
        assert!(!budget.grant_all(0, 2));
        assert_eq!(budget.fill(1), 1);
        assert_eq!(budget.remaining(), 0);
        let [top, mid, bottom] = budget.split(Rect::new(0, 0, 20, 4));
        assert_eq!((top.height, mid.height, bottom.height), (1, 2, 1));
    }

    #[test]
    fn block_overhead_and_horizontal_inset_measure_geometry() {
        assert_eq!(block_vertical_overhead(&Block::bordered()), 2);
        assert_eq!(block_vertical_overhead(&Block::default()), 0);
        assert_eq!(panel_min_height(), 3);

        let tight = horizontal_inset(Rect::new(0, 0, 12, 5), 1, 12);
        assert_eq!(tight, Rect::new(0, 0, 12, 5));
        let roomy = horizontal_inset(Rect::new(0, 0, 14, 5), 1, 12);
        assert_eq!(roomy, Rect::new(1, 0, 12, 5));
    }

    #[test]
    fn wrap_input_tracks_word_wrap_wide_chars_and_full_width_cursor_advance() {
        let text = "hello world";
        let wrapped = wrap_input(text, 6, 8);
        assert_eq!(
            wrapped
                .rows
                .iter()
                .map(|r| text.get(r.start..r.end).unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["hello ", "world"]
        );
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 0));

        // Exact width fit with cursor at end advances cursor onto a continuation row so it stays
        // strictly inside the viewport without overlapping the last glyph.
        let full = "» 1234567890";
        let wrapped_full = wrap_input(full, full.len(), 12);
        assert_eq!(wrapped_full.rows.len(), 2);
        assert_eq!((wrapped_full.cursor_row, wrapped_full.cursor_col), (1, 0));

        // Wide CJK characters never split across the right edge.
        let wide = "界界界";
        let wrapped_wide = wrap_input(wide, wide.len(), 5);
        assert_eq!(
            wrapped_wide
                .rows
                .iter()
                .map(|r| wide.get(r.start..r.end).unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["界界", "界"]
        );
        assert_eq!((wrapped_wide.cursor_row, wrapped_wide.cursor_col), (1, 2));
    }
}
