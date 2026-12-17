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

pub(super) fn centered_area(area: Rect, width: u16, height: u16) -> Rect {
    let [vertical] = Layout::vertical([Constraint::Percentage(height)])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    let [center] = Layout::horizontal([Constraint::Percentage(width)])
        .flex(ratatui::layout::Flex::Center)
        .areas(vertical);
    center
}
