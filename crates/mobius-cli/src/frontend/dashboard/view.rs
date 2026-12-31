use std::time::SystemTime;

use mobius::protocol::{
    FrontendActionListItem, FrontendListItemState, FrontendTone, FrontendWidget,
    FrontendWidgetContent,
};
use mobius_gateway::wire::{DailyUsage, ProfileSnapshot, SessionActivityState};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, HighlightSpacing, List, ListState, Paragraph, Wrap};

use super::state::{
    ActionInput, CapabilityOverlay, DashboardFocus, DashboardState, ordered_sessions,
};
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::terminal::terminal_text;
use crate::frontend::theme::{
    CHEVRON_PREFIX, LOGO_LINE, POPUP_WIDTH_PCT, Role, STATUS_ACTIVE, STATUS_IDLE, adaptive_panel,
    current, key_legend_compact, panel, selectable_list, selectable_list_focused,
};

const DEVICES_EMPTY_LABEL: &str = "No paired devices";
const USAGE_SAMPLE_ROW: &str = " Today      0 tokens";

pub(super) struct DashboardAreas {
    pub(super) header: Rect,
    pub(super) devices: Rect,
    pub(super) chats: Rect,
    pub(super) providers: Rect,
    pub(super) bots: Rect,
    pub(super) usage: Rect,
    pub(super) footer: Rect,
}

pub(super) fn render(frame: &mut ratatui::Frame<'_>, state: &mut DashboardState) {
    let theme = current();
    frame.render_widget(
        Block::default().style(theme.style(Role::Canvas)),
        frame.area(),
    );
    let areas = dashboard_areas(frame.area(), state.focus);
    if !areas.header.is_empty() {
        render_header(frame, areas.header, state);
    }
    if !areas.devices.is_empty() {
        render_devices(frame, areas.devices, state);
    }
    if !areas.chats.is_empty() {
        render_chats(frame, areas.chats, state);
    }
    if !areas.providers.is_empty() {
        render_providers(frame, areas.providers, state);
    }
    if !areas.bots.is_empty() {
        render_bots(frame, areas.bots, state);
    }
    if !areas.usage.is_empty() {
        render_usage(frame, areas.usage, state.profile.as_ref());
    }
    if !areas.footer.is_empty() {
        if let Some((_, label)) = &state.pending_unpair {
            frame.render_widget(
                Paragraph::new(format!(
                    " Unpair {}? · y confirm · n cancel ",
                    terminal_text(label)
                ))
                .style(theme.style(Role::Warning)),
                areas.footer,
            );
        } else if let Some(error) = &state.error {
            frame.render_widget(
                Paragraph::new(terminal_text(error)).style(theme.style(Role::Error)),
                areas.footer,
            );
        } else if state.pending_open.is_some() {
            frame.render_widget(
                Paragraph::new(" opening chat capabilities… ").style(theme.style(Role::Muted)),
                areas.footer,
            );
        } else {
            frame.render_widget(
                Paragraph::new(key_legend_compact(&[
                    ("tab", "devices/chats/Bots"),
                    ("↑↓", "scroll"),
                    ("enter", "open"),
                    ("u", "unpair"),
                    ("p", "provider"),
                    ("n", "new chats"),
                    ("i", "dictation"),
                    ("s", "bot swarm"),
                    ("r", "refresh"),
                    ("q", "quit"),
                ])),
                areas.footer,
            );
        }
    }
    if let Some(overlay) = state.overlay.as_mut() {
        render_capability_overlay(frame, overlay);
    }
}

pub(in crate::frontend) fn render_capability_overlay(
    frame: &mut ratatui::Frame<'_>,
    overlay: &mut CapabilityOverlay,
) {
    let area = crate::frontend::popup::centered_area(frame.area(), POPUP_WIDTH_PCT, 82);
    let inner = crate::frontend::popup::render(frame, area, panel(&overlay.title, true));
    let [body, footer] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let footer_line = if let Some(input) = overlay.input.as_ref() {
        render_action_input(frame, body, input);
        key_legend_compact(&[("type", "edit"), ("enter", "save"), ("esc", "cancel")])
    } else if overlay.open.is_none() {
        render_navigation_widgets(frame, body, overlay);
        key_legend_compact(&[("↑↓", "select"), ("enter", "open/run"), ("esc", "close")])
    } else {
        let mut option_list = std::mem::take(&mut overlay.option_list);
        let content = overlay
            .open_widget()
            .and_then(|widget| widget.content.as_ref());
        let footer = match content {
            Some(FrontendWidgetContent::ActionList { title, items, .. }) => {
                render_action_list(
                    frame,
                    body,
                    title,
                    items,
                    &mut option_list,
                    overlay.action_index,
                );
                key_legend_compact(&[
                    ("↑↓", "note"),
                    ("←→", "action"),
                    ("enter", "run"),
                    ("esc", "back"),
                ])
            }
            None => {
                frame.render_widget(Paragraph::new(" No content"), body);
                key_legend_compact(&[("esc", "back")])
            }
        };
        overlay.option_list = option_list;
        footer
    };
    frame.render_widget(Paragraph::new(footer_line), footer);
}

pub(super) fn render_action_input(frame: &mut ratatui::Frame<'_>, area: Rect, input: &ActionInput) {
    let block = Block::bordered()
        .border_style(current().style(Role::Border))
        .title(" Edit ");
    let inner = block.inner(area);
    let target = if inner.is_empty() {
        area
    } else {
        frame.render_widget(block, area);
        inner
    };
    let wrapped = layout::wrap_input(&input.text, input.cursor, target.width);
    layout::render_wrapped_input(
        frame,
        target,
        &input.text,
        &wrapped,
        current().style(Role::Text),
        true,
    );
}

pub(super) fn render_navigation_widgets(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    overlay: &mut CapabilityOverlay,
) {
    let theme = current();
    let lines = if overlay.widgets.is_empty() {
        empty("No capability views")
    } else {
        overlay
            .widgets
            .iter()
            .map(|(capability, widget)| {
                Line::from(vec![
                    Span::styled(
                        format!(" {}", terminal_text(widget_title(widget))),
                        theme
                            .style(tone_role(widget.tone))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" · {}", terminal_text(capability)),
                        theme.style(Role::Muted),
                    ),
                ])
            })
            .collect()
    };
    frame.render_stateful_widget(selectable_list(lines), area, &mut overlay.widget_list);
}

fn widget_title(widget: &FrontendWidget) -> &str {
    match widget.content.as_ref() {
        Some(FrontendWidgetContent::ActionList { title, .. }) => title,
        None => &widget.text,
    }
}

pub(super) fn render_action_list(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    title: &str,
    items: &[FrontendActionListItem],
    state: &mut ListState,
    selected_action: usize,
) {
    let theme = current();
    let [header, list] = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(format!(" {}", terminal_text(title)))
            .style(theme.style(Role::AccentStrong).add_modifier(Modifier::BOLD)),
        header,
    );
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(" No items").style(theme.style(Role::Muted)),
            list,
        );
        return;
    }
    let selected_item = state.selected().unwrap_or_default();
    let width = usize::from(list.width.saturating_sub(3));
    let lines = items
        .iter()
        .enumerate()
        .map(|(item_index, item)| {
            let (marker, note_style) = match item.state {
                FrontendListItemState::Plain => ("", theme.style(Role::Text)),
                FrontendListItemState::Pending => ("○ ", theme.style(Role::Muted)),
                FrontendListItemState::InProgress => ("◉ ", theme.style(Role::AccentStrong)),
                FrontendListItemState::Completed => (
                    "✓ ",
                    theme.style(Role::Muted).add_modifier(Modifier::CROSSED_OUT),
                ),
                FrontendListItemState::Failed => ("✕ ", theme.style(Role::Error)),
                FrontendListItemState::Interrupted => ("◌ ", theme.style(Role::Warning)),
            };
            let actions_width = item
                .actions
                .iter()
                .map(|action| Line::from(format!("[{}]", terminal_text(&action.label))).width())
                .sum::<usize>()
                .saturating_add(item.actions.len().saturating_sub(1) * 2);
            let note_width = width.saturating_sub(actions_width.saturating_add(1));
            let mut note = format!("{marker}{}", terminal_text(&item.text));
            if let Some(outcome) = &item.outcome {
                note.push_str(" · ");
                note.push_str(&terminal_text(outcome));
            }
            let note = truncate_terminal_width(note, note_width);
            let used = Line::from(note.as_str())
                .width()
                .saturating_add(actions_width);
            let padding = width.saturating_sub(used).max(1);
            let mut spans = vec![Span::styled(
                format!(" {note}{}", " ".repeat(padding)),
                note_style,
            )];
            for (action_index, action) in item.actions.iter().enumerate() {
                if action_index > 0 {
                    spans.push(Span::raw("  "));
                }
                let style = if item_index == selected_item && action_index == selected_action {
                    theme
                        .style(Role::AccentStrong)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    theme.style(tone_role(action.tone))
                };
                spans.push(Span::styled(
                    format!("[{}]", terminal_text(&action.label)),
                    style,
                ));
            }
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    frame.render_stateful_widget(
        List::new(lines)
            .highlight_symbol(CHEVRON_PREFIX)
            .highlight_spacing(HighlightSpacing::Always),
        list,
        state,
    );
}

pub(super) fn truncate_terminal_width(value: String, width: usize) -> String {
    if Line::from(value.as_str()).width() <= width {
        return value;
    }
    if width == 0 {
        return String::new();
    }
    let mut clipped = String::new();
    let mut used = 0;
    let content_width = width.saturating_sub(1);
    for character in value.chars() {
        let character_width = Line::from(character.to_string()).width();
        if used + character_width > content_width {
            break;
        }
        clipped.push(character);
        used += character_width;
    }
    clipped.push('…');
    clipped
}

const fn tone_role(tone: FrontendTone) -> Role {
    match tone {
        FrontendTone::Neutral => Role::Neutral,
        FrontendTone::Success => Role::Success,
        FrontendTone::Warning => Role::Warning,
        FrontendTone::Error => Role::Error,
    }
}

pub(super) fn dashboard_areas(area: Rect, focus: DashboardFocus) -> DashboardAreas {
    const HEADER: usize = 0;
    const BODY: usize = 1;
    const FOOTER: usize = 2;

    let min_panel_h = layout::panel_min_height();
    let mut budget = VerticalBudget::<3>::new(area.height);
    // 1. Body always receives at least one row; then primary header title and footer legend.
    budget.grant(BODY, 1);
    budget.grant(HEADER, 1);
    budget.grant(FOOTER, 1);
    // 2. Frame chrome for a single bordered body panel, then second header summary line.
    budget.grant(BODY, min_panel_h.saturating_sub(1));
    budget.grant(HEADER, 1);
    // 3. Reserve minimum vertical room for the 3-stacked right-column panels before spending rows
    //    on breathing padding under the header and footer.
    let grid_min_h = min_panel_h.saturating_mul(3);
    budget.grant(BODY, grid_min_h.saturating_sub(budget.granted(BODY)));
    budget.grant(HEADER, 1);
    budget.grant(FOOTER, 1);
    budget.fill(BODY);
    let [header, body, footer] = budget.split(area);

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
    let [devices, chats] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(left);
    let [providers, bots, usage] = Layout::vertical([
        Constraint::Percentage(34),
        Constraint::Percentage(38),
        Constraint::Percentage(28),
    ])
    .areas(right);
    let devices_empty_width = layout::line_width(&Line::from(CHEVRON_PREFIX))
        .saturating_add(1)
        .saturating_add(layout::line_width(&Line::from(DEVICES_EMPTY_LABEL)));
    let min_pane_inner_width =
        devices_empty_width.max(layout::line_width(&Line::from(USAGE_SAMPLE_ROW)));
    let panel_frame = Block::bordered();
    let grid_fits = [devices, chats, providers, bots, usage]
        .into_iter()
        .all(|rect| {
            let inner = panel_frame.inner(rect);
            inner.height >= 1 && inner.width >= min_pane_inner_width
        });
    if !grid_fits {
        let mut areas = DashboardAreas {
            header,
            devices: Rect::default(),
            chats: Rect::default(),
            providers: Rect::default(),
            bots: Rect::default(),
            usage: Rect::default(),
            footer,
        };
        match focus {
            DashboardFocus::Devices => areas.devices = body,
            DashboardFocus::Chats => areas.chats = body,
            DashboardFocus::Bots => areas.bots = body,
        }
        return areas;
    }
    DashboardAreas {
        header,
        devices,
        chats,
        providers,
        bots,
        usage,
        footer,
    }
}

pub(super) fn render_header(frame: &mut ratatui::Frame<'_>, area: Rect, state: &DashboardState) {
    let theme = current();
    let active_devices = state
        .clients
        .iter()
        .filter(|client| client.connections > 0)
        .count();
    let active_chats = state
        .gateway
        .sessions
        .iter()
        .filter(|session| session.activity.state != SessionActivityState::Idle)
        .count();
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(format!(" {LOGO_LINE} "), theme.style(Role::ThinkingSand)),
                Span::styled(
                    format!(
                        "MÖBIUS GATEWAY v{} ",
                        terminal_text(&state.gateway.gateway_version),
                    ),
                    theme.subheading(),
                ),
                Span::styled(&state.endpoint, theme.style(Role::Muted)),
            ]),
            Line::styled(
                format!(
                    " {active_devices}/{} devices active · {active_chats}/{} chats active",
                    state.clients.len(),
                    state.gateway.sessions.len()
                ),
                theme.style(Role::Text),
            ),
        ]),
        area,
    );
}

pub(super) fn render_devices(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &mut DashboardState,
) {
    let theme = current();
    let lines = if state.clients.is_empty() {
        empty(DEVICES_EMPTY_LABEL)
    } else {
        state
            .clients
            .iter()
            .map(|client| {
                let (symbol, status, role) = match client.connections {
                    0 => (STATUS_IDLE, "offline".into(), Role::Muted),
                    1 => (STATUS_ACTIVE, "active".into(), Role::Success),
                    connections => (
                        STATUS_ACTIVE,
                        format!("{connections} connections"),
                        Role::Success,
                    ),
                };
                let current =
                    if Some(client.client_id.as_str()) == state.current_client_id.as_deref() {
                        " · this device"
                    } else {
                        ""
                    };
                Line::styled(
                    format!(
                        " {symbol} {} · {status}{current}",
                        terminal_text(&client.label)
                    ),
                    theme.style(role),
                )
            })
            .collect()
    };
    let focused = state.focus == DashboardFocus::Devices;
    frame.render_stateful_widget(
        selectable_list_focused(lines, focused)
            .block(adaptive_panel("Devices", focused, area))
            .scroll_padding(1),
        area,
        &mut state.devices.list,
    );
}

pub(super) fn render_chats(frame: &mut ratatui::Frame<'_>, area: Rect, state: &mut DashboardState) {
    let theme = current();
    let lines = if state.gateway.sessions.is_empty() {
        empty("No chats")
    } else {
        ordered_sessions(&state.gateway.sessions)
            .map(|session| {
                let title = session
                    .title
                    .as_deref()
                    .or(session.first_user_message.as_deref())
                    .unwrap_or(&session.session_id);
                let (symbol, role) = match session.activity.state {
                    SessionActivityState::Idle => (STATUS_IDLE, Role::Muted),
                    SessionActivityState::Running => (STATUS_ACTIVE, Role::Success),
                    SessionActivityState::AwaitingApproval => (STATUS_ACTIVE, Role::Warning),
                };
                let bot = &*session.session_context.owner_id;
                let bot = state
                    .gateway
                    .bots
                    .iter()
                    .find(|candidate| *candidate.id == *bot)
                    .map_or_else(String::new, |bot| format!(" · @{}", bot.handle));
                Line::styled(
                    format!(
                        " {symbol} {}{bot} · {}{}",
                        activity_label(session.activity.state),
                        terminal_text(title),
                        crate::frontend::terminal::chat_indicators(&session.activity)
                    ),
                    theme.style(role),
                )
            })
            .collect()
    };
    let focused = state.focus == DashboardFocus::Chats;
    frame.render_stateful_widget(
        selectable_list_focused(lines, focused)
            .block(adaptive_panel("Chats", focused, area))
            .scroll_padding(1),
        area,
        &mut state.chats.list,
    );
}

pub(super) fn render_providers(frame: &mut ratatui::Frame<'_>, area: Rect, state: &DashboardState) {
    let lines = if state.gateway.provider_instances.is_empty() {
        empty("No providers configured · press p")
    } else {
        state
            .gateway
            .provider_instances
            .iter()
            .map(|instance| {
                Line::from(format!(
                    " {STATUS_ACTIVE} {} · {}",
                    terminal_text(&instance.label),
                    terminal_text(&instance.selection.model)
                ))
            })
            .collect()
    };
    frame.render_widget(
        Paragraph::new(lines)
            .block(adaptive_panel("Providers", false, area))
            .wrap(Wrap { trim: true }),
        area,
    );
}

pub(super) fn render_bots(frame: &mut ratatui::Frame<'_>, area: Rect, state: &mut DashboardState) {
    let lines = if state.gateway.bots.is_empty() {
        empty("No Bots")
    } else {
        state
            .gateway
            .bots
            .iter()
            .map(|bot| {
                Line::from(format!(
                    " @{} · {} · {}",
                    terminal_text(&bot.handle),
                    terminal_text(&bot.name),
                    terminal_text(&crate::frontend::bots::bot_runtime(bot, &state.gateway))
                ))
            })
            .collect()
    };
    let focused = state.focus == DashboardFocus::Bots;
    frame.render_stateful_widget(
        selectable_list_focused(lines, focused)
            .block(adaptive_panel("Bots", focused, area))
            .scroll_padding(1),
        area,
        &mut state.bots.list,
    );
}

pub(super) fn render_usage(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    profile: Option<&ProfileSnapshot>,
) {
    let lines = profile.map_or_else(
        || empty("Loading usage…"),
        |profile| {
            let today = mobius_gateway::config::unix_day(SystemTime::now())
                .map_or(0_i64, |day| token_total_for_day(&profile.daily_usage, day));
            let total = profile.daily_usage.iter().fold(0_i64, |total, entry| {
                total.saturating_add(entry.usage.total_tokens)
            });
            let stats = &profile.run_stats.completed;
            vec![
                Line::from(format!(
                    " Today      {} tokens",
                    mobius::protocol::grouped_count(today)
                )),
                Line::from(format!(
                    " Runs       {} · {} failed · {} aborted",
                    mobius::protocol::grouped_count(stats.run_count),
                    mobius::protocol::grouped_count(stats.failed_run_count),
                    mobius::protocol::grouped_count(stats.aborted_run_count)
                )),
                Line::from(format!(
                    " Calls      {} model · {} tool · {} failed",
                    mobius::protocol::grouped_count(stats.model_calls),
                    mobius::protocol::grouped_count(stats.tool_calls),
                    mobius::protocol::grouped_count(stats.failed_tool_calls)
                )),
                Line::from(format!(
                    " Run time   {}",
                    crate::frontend::terminal::elapsed_label(std::time::Duration::from_millis(
                        stats.elapsed_ms
                    ))
                )),
                Line::from(format!(
                    " 364 days   {} tokens",
                    mobius::protocol::grouped_count(total)
                )),
            ]
        },
    );
    frame.render_widget(
        Paragraph::new(lines).block(adaptive_panel("Usage", false, area)),
        area,
    );
}

pub(super) fn token_total_for_day(usage: &[DailyUsage], unix_day: u64) -> i64 {
    usage
        .iter()
        .filter(|entry| entry.unix_day == unix_day)
        .fold(0_i64, |total, entry| {
            total.saturating_add(entry.usage.total_tokens)
        })
}

pub(super) fn empty(message: &str) -> Vec<Line<'static>> {
    vec![Line::styled(
        format!(" {}", terminal_text(message)),
        current().style(Role::Muted),
    )]
}

const fn activity_label(state: SessionActivityState) -> &'static str {
    match state {
        SessionActivityState::Idle => "idle",
        SessionActivityState::Running => "running",
        SessionActivityState::AwaitingApproval => "approval",
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::truncate_terminal_width;

    #[test]
    fn truncation_moves_fitting_text_and_preserves_unicode_width() {
        let text = String::from("界a");
        let pointer = text.as_ptr();
        let fitted = truncate_terminal_width(text, 3);
        assert_eq!(fitted, "界a");
        assert_eq!(fitted.as_ptr(), pointer);
        assert_eq!(truncate_terminal_width("界ab".into(), 3), "界…");
        assert_eq!(truncate_terminal_width("界ab".into(), 2), "…");
        assert_eq!(truncate_terminal_width("界ab".into(), 0), "");
    }
}
