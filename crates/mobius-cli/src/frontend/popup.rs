//! Shared frame for terminal popups. Each view renders its content in the returned area.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, Clear};

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, border: Block<'_>) -> Rect {
    frame.render_widget(Clear, area);
    let inner = border.inner(area);
    if inner.is_empty() {
        return area;
    }
    frame.render_widget(border, area);
    inner
}

/// Centers a popup at `(width_pct, height_pct)` of `area`, expanding to use the full viewport
/// on compact terminals so outer margins never starve modal inputs or list rows.
pub(super) fn centered_area(area: Rect, width_pct: u16, height_pct: u16) -> Rect {
    const MARGIN_MIN_WIDTH: u16 = 60;
    const MARGIN_MIN_HEIGHT: u16 = 16;
    if area.is_empty() {
        return area;
    }
    let popup_w = if area.width < MARGIN_MIN_WIDTH {
        area.width
    } else {
        u16::try_from(u32::from(area.width) * u32::from(width_pct) / 100)
            .unwrap_or(area.width)
            .clamp(1, area.width)
    };
    let popup_h = if area.height < MARGIN_MIN_HEIGHT {
        area.height
    } else {
        u16::try_from(u32::from(area.height) * u32::from(height_pct) / 100)
            .unwrap_or(area.height)
            .clamp(1, area.height)
    };
    let [vertical] = Layout::vertical([Constraint::Length(popup_h)])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    let [center] = Layout::horizontal([Constraint::Length(popup_w)])
        .flex(ratatui::layout::Flex::Center)
        .areas(vertical);
    center
}
