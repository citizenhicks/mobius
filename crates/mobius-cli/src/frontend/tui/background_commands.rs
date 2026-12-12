//! Read-only view of the sandbox's session-scoped command list.

use mobius::protocol::{FrontendActionListItem, FrontendListItemState};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::PreviewState;
use crate::frontend::catalog::BackgroundJobs;
use crate::frontend::popup;
use crate::frontend::terminal::terminal_line;
use crate::frontend::theme::{
    PREVIEW_POPUP_HEIGHT_PCT, PREVIEW_POPUP_WIDTH_PCT, Role, current, key_legend_compact, panel,
};

const HOTKEY: &str = "Ctrl+G";

pub(super) fn toggle_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL
}

pub(super) fn status_hint(
    jobs: &BackgroundJobs<'_>,
    room: usize,
    open: bool,
    offline: bool,
) -> String {
    if jobs.items.is_empty() {
        return String::new();
    }
    let (label, compact) = match (offline, jobs.running) {
        (true, _) => ("background commands".into(), "commands".into()),
        (false, 0) => ("recent background commands".into(), "recent".into()),
        (false, 1) => ("1 background command running".into(), "1 running".into()),
        (false, n) => (
            format!("{n} background commands running"),
            format!("{n} running"),
        ),
    };
    let action = if open { "close" } else { "expand" };
    [
        format!("· {label} ({HOTKEY} to {action}) "),
        format!("· {compact} ({HOTKEY}) "),
        format!("· {HOTKEY} "),
    ]
    .into_iter()
    .find(|hint| Line::from(hint.as_str()).width() <= room)
    .unwrap_or_default()
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    chat: Rect,
    preview: &mut PreviewState,
    items: &[FrontendActionListItem],
    offline: bool,
) {
    let area = popup::centered_area(
        if chat.height >= 5 { chat } else { frame.area() },
        PREVIEW_POPUP_WIDTH_PCT,
        PREVIEW_POPUP_HEIGHT_PCT,
    );
    let theme = current();
    let qualifier = if offline { " · last reported" } else { "" };
    let block =
        panel(format!("{}{qualifier}", preview.title), true).title_bottom(key_legend_compact(&[
            ("esc", "close"),
            ("↑/↓", "scroll"),
            ("PgUp/PgDn", "page"),
        ]));
    let inner = popup::render(frame, area, block);
    if inner.is_empty() {
        return;
    }
    let mut lines = Vec::new();
    for item in items {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let (label, role) = match item.state {
            FrontendListItemState::InProgress => ("Running", Role::BackgroundCommand),
            FrontendListItemState::Completed => ("Completed", Role::Success),
            FrontendListItemState::Failed => ("Failed", Role::Error),
            FrontendListItemState::Interrupted => ("Stopped", Role::Warning),
            FrontendListItemState::Pending => ("Pending", Role::Muted),
            FrontendListItemState::Plain => ("Command", Role::Muted),
        };
        lines.push(Line::from(vec![
            Span::styled(label, theme.style(role)),
            Span::styled(
                format!(" · {}", terminal_line(&item.id)),
                theme.style(Role::Muted),
            ),
        ]));
        lines.push(Line::styled(
            terminal_line(&item.text),
            theme.style(Role::Text),
        ));
        if let Some(outcome) = &item.outcome {
            lines.push(Line::styled(terminal_line(outcome), theme.style(role)));
        }
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            "No background commands.",
            theme.style(Role::Muted),
        ));
    }
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let viewport = &mut preview.viewport;
    viewport.update(paragraph.line_count(inner.width), usize::from(inner.height));
    let scroll = u16::try_from(viewport.effective_scroll()).unwrap_or(u16::MAX);
    frame.render_widget(paragraph.scroll((scroll, 0)), inner);
}
