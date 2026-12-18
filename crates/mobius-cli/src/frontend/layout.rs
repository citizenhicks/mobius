//! Content-driven, priority-ordered viewport allocation shared across `mobius-cli` screens.
//!
//! Screens measure their actual rendered content (`Line` counts, wrapped paragraph heights, and
//! `Block::inner` chrome overhead) and grant space in priority order through [`VerticalBudget`]
//! instead of branching on hardcoded terminal dimensions.

use ratatui::layout::{Constraint, Layout, Rect};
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
}
