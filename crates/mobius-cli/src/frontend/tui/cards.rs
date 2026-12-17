//! Decision cards drawn under the chat: a dotted braille rim with a dithered glow in the top-right
//! corner, no fill, so they read on any terminal background.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{TuiState, dither};
use crate::frontend::terminal::terminal_text;
use crate::frontend::theme::{Role, current};
use mobius::protocol::{ExecApprovalRequestEvent, FrontendActionListItem};

/// The widest a card grows, so wide terminals keep it a readable block.
const MAX_CARD_WIDTH: u16 = 64;
const GLOW_COLUMNS: u16 = 10;
const GLOW_ROWS: u16 = 3;
/// Top and bottom rim lines emitted by [`push_card`].
const CARD_RIM_ROWS: usize = 2;
/// Preview lines an approval card shows for one call before folding the rest.
const MAX_APPROVAL_PREVIEW_LINES: usize = 8;

const fn take_rows(remaining: &mut usize, cost: usize) -> bool {
    if *remaining >= cost {
        *remaining -= cost;
        true
    } else {
        false
    }
}

fn can_frame_width(width: u16) -> bool {
    usize::from(width.min(MAX_CARD_WIDTH))
        .checked_sub(2)
        .is_some_and(|inner| inner > usize::from(GLOW_COLUMNS))
}

/// The front approval request: each call by its tool's own preview, then the choices in a row.
/// Allocates rows from `max_height` by priority (call headings & choices first, then reason,
/// frame rims, hint, previews, and spacer) so headers and numbered choices stay visible on any
/// viewport height.
pub(super) fn approval_card_lines(
    state: &TuiState,
    request: &ExecApprovalRequestEvent,
    width: u16,
    max_height: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let max_rows = usize::from(max_height);
    if max_rows == 0 {
        return lines;
    }
    let theme = current();
    let call_count = request.calls.len();
    let essential_rows = call_count.max(1).saturating_add(1);
    let mut remaining = max_rows.saturating_sub(essential_rows);
    let has_reason = !request.reason.is_empty() || state.approvals.len() > 1;
    let show_reason = has_reason && take_rows(&mut remaining, 1);
    let framed = can_frame_width(width) && take_rows(&mut remaining, CARD_RIM_ROWS);
    let show_hint = take_rows(&mut remaining, 1);

    let call_previews: Vec<(String, String)> = request
        .calls
        .iter()
        .map(|call| match call.preview.as_ref() {
            Some(preview) => (terminal_text(&preview.title), terminal_text(&preview.text)),
            None => (
                terminal_text(&call.name),
                terminal_text(&call.arguments.to_string()),
            ),
        })
        .collect();
    let per_call_preview = remaining
        .checked_div(call_count)
        .unwrap_or(0)
        .min(MAX_APPROVAL_PREVIEW_LINES);
    let used_preview: usize = call_previews
        .iter()
        .map(|(_, preview)| preview.lines().count().min(per_call_preview))
        .sum();
    remaining = remaining.saturating_sub(used_preview);
    let show_spacer = take_rows(&mut remaining, 1);

    let mut body = Vec::new();
    for (index, (title, preview)) in call_previews.into_iter().enumerate() {
        let mut heading = Vec::new();
        if index == 0 {
            heading.push(Span::styled(" ALLOW ", theme.chip(Role::Warning)));
            heading.push(Span::raw(" "));
        } else {
            heading.push(Span::raw("        "));
        }
        heading.push(Span::styled(
            title,
            theme.style(Role::Text).add_modifier(Modifier::BOLD),
        ));
        body.push(Line::from(heading));
        if per_call_preview > 0 {
            let total_lines = preview.lines().count();
            if total_lines > 0 {
                let show = if total_lines > per_call_preview {
                    per_call_preview.saturating_sub(1)
                } else {
                    total_lines
                };
                for line in preview.lines().take(show) {
                    body.push(Line::styled(line.to_owned(), theme.style(Role::Code)));
                }
                let hidden = total_lines.saturating_sub(show);
                if hidden > 0 {
                    body.push(Line::styled(
                        format!("… +{hidden} lines"),
                        theme.style(Role::Muted),
                    ));
                }
            }
        }
    }
    if show_reason {
        let mut reason = terminal_text(&request.reason);
        if state.approvals.len() > 1 {
            reason = format!("{reason} · 1 of {} pending", state.approvals.len());
        }
        body.push(Line::styled(reason, theme.style(Role::Muted)));
    }
    if show_spacer {
        body.push(Line::default());
    }
    let mut choices = Vec::new();
    for (index, label) in super::input::APPROVAL_CHOICES.iter().enumerate() {
        if index > 0 {
            choices.push(Span::raw("  "));
        }
        let stop = index + 1 == super::input::APPROVAL_CHOICES.len();
        let key_role = if stop { Role::Error } else { Role::Accent };
        if index == state.approval_selection {
            choices.push(Span::styled(
                format!(" {} {label} ", index + 1),
                theme.chip(key_role),
            ));
        } else {
            choices.push(Span::styled(
                format!("{}", index + 1),
                theme.style(key_role).add_modifier(Modifier::BOLD),
            ));
            choices.push(Span::styled(
                format!(" {label}"),
                theme.style(if stop { Role::Error } else { Role::Text }),
            ));
        }
    }
    body.push(Line::from(choices));
    let body_budget = max_rows
        .saturating_sub(if framed { CARD_RIM_ROWS } else { 0 })
        .saturating_sub(usize::from(show_hint));
    if body.len() > body_budget {
        let last = body.pop();
        if body_budget >= 2 {
            body.truncate(body_budget - 1);
        } else {
            body.clear();
        }
        if let Some(choices_line) = last {
            body.push(choices_line);
        }
    }
    if framed {
        push_card(&mut lines, body, Role::Warning, width);
    } else {
        let fit_width = usize::from(width.min(MAX_CARD_WIDTH));
        lines.extend(body.into_iter().map(|line| fit(line, fit_width)));
    }
    if show_hint && lines.len() < max_rows {
        lines.push(fit(
            Line::styled(
                "  ←→ choose · Enter confirm · 1-4 pick · or type why not",
                theme.style(Role::Muted),
            ),
            usize::from(width),
        ));
    }
    lines.truncate(max_rows);
    lines
}

/// An open capability question with its choices numbered for a single key press.
pub(super) fn question_card_lines(
    state: &TuiState,
    question: &FrontendActionListItem,
    width: u16,
    max_height: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let max_rows = usize::from(max_height);
    if max_rows == 0 {
        return lines;
    }
    let theme = current();
    let essential_rows = max_rows.min(2);
    let mut remaining = max_rows.saturating_sub(essential_rows);
    let framed = can_frame_width(width) && take_rows(&mut remaining, CARD_RIM_ROWS);
    let show_hint = take_rows(&mut remaining, 1);
    let mut body = vec![Line::from(vec![
        Span::styled(" ASK ", theme.chip(Role::Accent)),
        Span::raw(" "),
        Span::styled(
            terminal_text(&question.text),
            theme.style(Role::Text).add_modifier(Modifier::BOLD),
        ),
    ])];
    let mut choices = Vec::new();
    for (index, action) in question.actions.iter().enumerate() {
        if index > 0 {
            choices.push(Span::raw("  "));
        }
        choices.push(Span::styled(
            format!("{}", index + 1),
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
        choices.push(Span::styled(
            format!(" {}", terminal_text(&action.label)),
            theme.style(Role::Text),
        ));
    }
    if max_rows == 1 {
        body = vec![Line::from(choices)];
    } else {
        body.push(Line::from(choices));
    }
    if framed {
        push_card(&mut lines, body, Role::Accent, width);
    } else {
        let fit_width = usize::from(width.min(MAX_CARD_WIDTH));
        lines.extend(body.into_iter().map(|line| fit(line, fit_width)));
    }
    if show_hint && lines.len() < max_rows {
        let hint = if state.question_answer.is_some() {
            Line::styled(
                "  type your answer and press Enter · Esc cancels",
                theme.style(Role::Warning),
            )
        } else {
            Line::styled(
                "  press a number to answer, or keep chatting",
                theme.style(Role::Muted),
            )
        };
        lines.push(fit(hint, usize::from(width)));
    }
    lines.truncate(max_rows);
    lines
}

/// Frames `body` on a dotted rail of `role` colour, between top and bottom rims that fade out to
/// the right, with a glow in the top-right corner. The card stays open on the right, so a row
/// that runs long never misaligns an edge; rows are still cut at the card's width.
fn push_card(lines: &mut Vec<Line<'static>>, body: Vec<Line<'static>>, role: Role, width: u16) {
    let theme = current();
    let rim = theme.style(role);
    let width = width.min(MAX_CARD_WIDTH);
    // The rail and its space come before the content.
    let Some(inner) = usize::from(width)
        .checked_sub(2)
        .filter(|inner| *inner > usize::from(GLOW_COLUMNS))
    else {
        lines.extend(body.into_iter().map(|line| fit(line, usize::from(width))));
        return;
    };
    let glow_width = usize::from(GLOW_COLUMNS);
    let rim_width = width.saturating_sub(1);
    lines.push(Line::styled(format!("⢀{}", dither::rim(rim_width, 3)), rim));
    for (row, line) in (0_u16..).zip(body) {
        // The glow gives way to any row that needs the full width.
        let glow = (row < GLOW_ROWS && line.width() + glow_width < inner)
            .then(|| dither::corner_glow(GLOW_COLUMNS, row, GLOW_ROWS));
        let mut spans = vec![Span::styled("⢸ ", rim)];
        match glow {
            Some(glow) => {
                let room = inner - glow_width;
                let used = line.width();
                spans.extend(line.spans);
                spans.push(Span::raw(" ".repeat(room - used)));
                spans.push(Span::styled(glow, rim));
            }
            None => spans.extend(fit(line, inner).spans),
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::styled(format!("⠈{}", dither::rim(rim_width, 0)), rim));
}

/// `line` cut to at most `width` display columns.
fn fit(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let style: Style = span.style;
        let mut kept = String::new();
        for character in span.content.chars() {
            let cell = Span::raw(character.to_string()).width();
            if used + cell > width.saturating_sub(1) {
                break;
            }
            used += cell;
            kept.push(character);
        }
        let truncated = kept.len() < span.content.len();
        spans.push(Span::styled(kept, style));
        if truncated {
            spans.push(Span::styled("…", style));
            break;
        }
    }
    Line::from(spans)
}
