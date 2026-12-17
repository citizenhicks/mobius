use mobius_gateway::wire::{ReadyPayload, SessionActivityState, SessionRecord};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::state::{
    Density, PreviewEntry, PreviewRole, ResumeFocus, ResumeState, ScopeFilter, SortOrder,
    StatusFilter, bot_handle, session_status_summary,
};
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::terminal::{
    now_unix_secs, relative_time, session_needs_you, session_title, shorten_home, terminal_line,
    truncate_width,
};
use crate::frontend::theme::{
    CHEVRON_PREFIX, CURSOR_BLOCK, CURSOR_CARET, PREVIEW_MIN_SPLIT_WIDTH, Role, STATUS_ACTIVE,
    STATUS_CURRENT, STATUS_PINNED, current, key_legend, pad_line, page_title, render_vertical_rule,
    rule_line, rule_with_counter, session_tint,
};

const TIME_COL_WIDTH: usize = 9;

pub(super) fn render(frame: &mut Frame<'_>, state: &mut ResumeState, gateway: &ReadyPayload) {
    render_at(frame, state, gateway, now_unix_secs());
}

pub(super) fn render_at(
    frame: &mut Frame<'_>,
    state: &mut ResumeState,
    gateway: &ReadyPayload,
    now_secs: i64,
) {
    const TITLE: usize = 0;
    const SPACER_1: usize = 1;
    const CONTROLS: usize = 2;
    const SPACER_2: usize = 3;
    const SEARCH: usize = 4;
    const SPACER_3: usize = 5;
    const BODY: usize = 6;
    const DIVIDER: usize = 7;
    const FOOTER: usize = 8;

    let theme = current();
    let area = frame.area();
    frame.render_widget(Block::default().style(theme.style(Role::Canvas)), area);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let filtered = state.filtered_indices(gateway);
    let title_line = page_title("Resume a previous session");
    let inner = layout::horizontal_inset(area, 1, layout::line_width(&title_line));
    let footer_lines = footer_lines(state);
    let footer_len = layout::line_count(&footer_lines);
    let row_height = u16::try_from(state.density.rows_per_item()).unwrap_or(1);

    let mut budget = VerticalBudget::<9>::new(inner.height);
    // 1. Core interactive search bar and at least one session row.
    budget.grant(SEARCH, 1);
    budget.grant(BODY, 1);
    // 2. Active delete confirmation lives in the divider row; keep it visible before chrome.
    if state.confirm_delete.is_some() {
        budget.grant(DIVIDER, 1);
    }
    // 3. Primary chrome rows.
    budget.grant(TITLE, 1);
    budget.grant(FOOTER, footer_len.min(1));
    budget.grant(CONTROLS, 1);
    if state.confirm_delete.is_none() {
        budget.grant(DIVIDER, 1);
    }
    // 4. Give the list room for multiple session items before expanding secondary footer/spacers.
    budget.grant(BODY, row_height.saturating_mul(2).saturating_sub(1));
    budget.grant(FOOTER, footer_len.saturating_sub(1));
    if budget.remaining() >= 3 {
        budget.grant(SPACER_1, 1);
        budget.grant(SPACER_2, 1);
        budget.grant(SPACER_3, 1);
    }
    budget.fill(BODY);
    let [
        title_area,
        _,
        controls_area,
        _,
        search_area,
        _,
        body_area,
        divider_area,
        footer_area,
    ] = budget.split(inner);

    if !title_area.is_empty() {
        frame.render_widget(Paragraph::new(title_line), title_area);
    }
    if !controls_area.is_empty() {
        render_controls(frame, controls_area, state);
    }
    if !search_area.is_empty() {
        render_search(frame, search_area, state);
    }

    if !body_area.is_empty() {
        let show_preview = state.preview_open && body_area.width >= PREVIEW_MIN_SPLIT_WIDTH;
        if show_preview {
            let list_width = body_area.width * 54 / 100;
            let preview_width = body_area.width.saturating_sub(list_width + 1);
            let [list_area, sep_area, preview_area] = Layout::horizontal([
                Constraint::Length(list_width),
                Constraint::Length(1),
                Constraint::Length(preview_width),
            ])
            .areas(body_area);
            render_list(frame, list_area, state, gateway, &filtered, now_secs);
            render_vertical_rule(frame, sep_area);
            render_preview(frame, preview_area, state, gateway, &filtered, now_secs);
        } else {
            render_list(frame, body_area, state, gateway, &filtered, now_secs);
        }
    }

    if !divider_area.is_empty() {
        render_divider(frame, divider_area, state, gateway, &filtered);
    }
    if !footer_area.is_empty() {
        frame.render_widget(Paragraph::new(footer_lines), footer_area);
    }
}

fn render_controls(frame: &mut Frame<'_>, area: Rect, state: &ResumeState) {
    let theme = current();
    let label_style = |focus| {
        if state.focus == focus {
            theme.style(Role::Accent).add_modifier(Modifier::BOLD)
        } else {
            theme.style(Role::Muted)
        }
    };
    let pill = |text: &str, active: bool, focus: ResumeFocus| {
        Span::styled(
            format!(" {text} "),
            theme.pill(active, state.focus == focus),
        )
    };
    let line = Line::from(vec![
        Span::styled("Filter: ", label_style(ResumeFocus::Filter)),
        pill("Cwd", state.scope == ScopeFilter::Cwd, ResumeFocus::Filter),
        Span::raw(" "),
        pill("All", state.scope == ScopeFilter::All, ResumeFocus::Filter),
        Span::raw("   "),
        Span::styled("Status: ", label_style(ResumeFocus::Status)),
        pill(
            "All",
            state.status == StatusFilter::All,
            ResumeFocus::Status,
        ),
        Span::raw(" "),
        pill(
            "Pinned",
            state.status == StatusFilter::Pinned,
            ResumeFocus::Status,
        ),
        Span::raw(" "),
        pill(
            "Needs you",
            state.status == StatusFilter::NeedsYou,
            ResumeFocus::Status,
        ),
        Span::raw("   "),
        Span::styled("Sort: ", label_style(ResumeFocus::Sort)),
        pill(
            "Updated",
            state.sort == SortOrder::Updated,
            ResumeFocus::Sort,
        ),
        Span::raw(" "),
        pill(
            "Created",
            state.sort == SortOrder::Created,
            ResumeFocus::Sort,
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_search(frame: &mut Frame<'_>, area: Rect, state: &ResumeState) {
    let theme = current();
    let line = if state.query.is_empty() {
        let mut spans = Vec::new();
        if state.focus == ResumeFocus::Search {
            spans.push(Span::styled(CURSOR_CARET, theme.style(Role::Accent)));
        }
        spans.push(Span::styled("Type to search", theme.style(Role::Muted)));
        Line::from(spans)
    } else {
        let mut spans = vec![Span::styled(
            terminal_line(&state.query),
            theme.style(Role::Text),
        )];
        if state.focus == ResumeFocus::Search {
            spans.push(Span::styled(CURSOR_BLOCK, theme.style(Role::Accent)));
        }
        Line::from(spans)
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn render_list(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut ResumeState,
    gateway: &ReadyPayload,
    filtered: &[usize],
    now_secs: i64,
) {
    let theme = current();
    if filtered.is_empty() {
        state.visible_items = 1;
        state.clamp(0);
        let hint = if !state.query.is_empty() {
            "No sessions match your search · Esc clears search"
        } else if state.scope == ScopeFilter::Cwd {
            "No sessions in this workspace · Tab → Filter → All"
        } else {
            "No saved sessions"
        };
        frame.render_widget(
            Paragraph::new(Line::styled(hint, theme.style(Role::Muted))),
            area,
        );
        return;
    }

    let rows_per_item = state.density.rows_per_item();
    let total_rows = usize::from(area.height);
    let max_without_more = (total_rows / rows_per_item).max(1);
    let has_overflow = filtered.len() > max_without_more;
    let list_rows = if has_overflow {
        total_rows.saturating_sub(1)
    } else {
        total_rows
    };
    let visible_items = (list_rows / rows_per_item).max(1);
    state.visible_items = visible_items;
    state.clamp(filtered.len());

    let start = state.scroll;
    let end = (start + visible_items).min(filtered.len());
    let has_more_below = end < filtered.len();
    let width = usize::from(area.width);
    let mut lines = Vec::with_capacity(total_rows);

    let context = RowContext {
        state,
        gateway,
        width,
        now_secs,
    };
    for (slot, (filtered_pos, &session_index)) in filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_items)
        .enumerate()
    {
        let Some(session) = gateway.sessions.get(session_index) else {
            continue;
        };
        let selected = filtered_pos == state.selected;
        let striped = slot % 2 == 1;
        push_session_rows(&mut lines, session, &context, selected, striped);
    }

    if has_more_below {
        lines.push(Line::styled("↓ more", theme.style(Role::Info)));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

struct RowContext<'a> {
    state: &'a ResumeState,
    gateway: &'a ReadyPayload,
    width: usize,
    now_secs: i64,
}

fn push_session_rows(
    lines: &mut Vec<Line<'static>>,
    session: &SessionRecord,
    context: &RowContext<'_>,
    selected: bool,
    striped: bool,
) {
    let RowContext {
        state,
        gateway,
        width,
        now_secs,
    } = *context;
    let theme = current();
    let row_bg = if selected {
        theme.selection_bar()
    } else if striped {
        theme.row_stripe()
    } else {
        Style::default()
    };
    let timestamp = match state.sort {
        SortOrder::Updated => session.updated_at,
        SortOrder::Created => session.created_at,
    };
    let age = relative_time(timestamp, now_secs);
    let age_padded = format!("{age:<TIME_COL_WIDTH$}");
    let chevron = if selected { CHEVRON_PREFIX } else { "  " };
    let (badge, badge_role) = session_badge(session, state.context.current_session_id.as_ref());
    let badge_width = if badge.is_empty() {
        0
    } else {
        Line::from(badge).width() + 1
    };
    let title_budget = width.saturating_sub(2 + TIME_COL_WIDTH + badge_width + 1);
    let title = truncate_width(&session_title(session), title_budget);

    let (chevron_style, age_style, title_style, badge_style) = if selected {
        (
            theme.selection_bar(),
            theme.selection_bar_muted(),
            theme.selection_bar(),
            theme.selection_bar(),
        )
    } else {
        let base = if striped {
            theme.row_stripe()
        } else {
            Style::default()
        };
        (
            base.patch(theme.style(Role::Muted)),
            base.patch(theme.style(Role::Muted)),
            base.patch(theme.style(session_tint(&session.session_id))),
            base.patch(theme.style(badge_role)),
        )
    };

    let mut primary = vec![
        Span::styled(chevron, chevron_style),
        Span::styled(age_padded, age_style),
    ];
    if !badge.is_empty() {
        primary.push(Span::styled(format!("{badge} "), badge_style));
    }
    primary.push(Span::styled(title, title_style));
    pad_line(&mut primary, width, row_bg);
    lines.push(Line::from(primary));

    if state.density == Density::Comfy {
        let mut details = Vec::new();
        if state.context.current_session_id.as_ref() == Some(&session.session_id) {
            details.push("current".to_owned());
        }
        details.push(session_status_summary(session));
        if let Some(workspace) = session.session_context.workspace_label.as_deref() {
            details.push(shorten_home(workspace));
        } else {
            details.push("Bot conversation".to_owned());
        }
        if let Some(handle) = bot_handle(&session.session_context.owner_id, &gateway.bots) {
            details.push(format!("@{handle}"));
        }
        let indent = " ".repeat(2 + TIME_COL_WIDTH);
        let detail_budget = width.saturating_sub(indent.len() + 1);
        let detail_text = truncate_width(&details.join(" · "), detail_budget);
        let detail_style = if selected {
            theme.selection_bar_muted()
        } else if striped {
            theme.row_stripe().patch(theme.style(Role::Muted))
        } else {
            theme.style(Role::Muted)
        };
        let mut secondary = vec![
            Span::styled(indent, row_bg),
            Span::styled(detail_text, detail_style),
        ];
        pad_line(&mut secondary, width, row_bg);
        lines.push(Line::from(secondary));
    }
}

fn session_badge(
    session: &SessionRecord,
    current_id: Option<&mobius::SessionId>,
) -> (&'static str, Role) {
    if session_needs_you(session) {
        (STATUS_ACTIVE, Role::Warning)
    } else if session.activity.state == SessionActivityState::Running {
        (STATUS_ACTIVE, Role::Success)
    } else if session.pinned {
        (STATUS_PINNED, Role::ThinkingSand)
    } else if current_id == Some(&session.session_id) {
        (STATUS_CURRENT, Role::Info)
    } else {
        ("", Role::Muted)
    }
}

fn render_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ResumeState,
    gateway: &ReadyPayload,
    filtered: &[usize],
    now_secs: i64,
) {
    let theme = current();
    if area.width < 6 || area.height < 3 {
        return;
    }
    let padded = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(1),
        area.height,
    );
    let Some(session) = state.selected_session(gateway, filtered) else {
        frame.render_widget(
            Paragraph::new(Line::styled(
                "No session selected",
                theme.style(Role::Muted),
            )),
            padded,
        );
        return;
    };
    let [meta_area, rule_area, transcript_area] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(padded);

    let title = truncate_width(&session_title(session), usize::from(meta_area.width));
    let workspace = session
        .session_context
        .workspace_label
        .as_deref()
        .map_or_else(|| "Bot conversation".to_owned(), shorten_home);
    let bot = bot_handle(&session.session_context.owner_id, &gateway.bots)
        .map_or_else(String::new, |handle| format!(" · @{handle}"));
    let meta_sub = truncate_width(
        &format!(
            "{workspace}{bot} · {} · updated {}",
            session_status_summary(session),
            relative_time(session.updated_at, now_secs),
        ),
        usize::from(meta_area.width),
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(title, theme.heading()),
            Line::styled(meta_sub, theme.style(Role::Muted)),
        ]),
        meta_area,
    );
    frame.render_widget(Paragraph::new(rule_line(rule_area.width)), rule_area);

    let preview_width = usize::from(transcript_area.width).max(1);
    let body_lines: Vec<Line<'static>> = match state.previews.get(&session.session_id) {
        None | Some(PreviewEntry::Loading) => {
            vec![Line::styled("Loading preview…", theme.style(Role::Muted))]
        }
        Some(PreviewEntry::Error(error)) => {
            vec![Line::styled(terminal_line(error), theme.style(Role::Error))]
        }
        Some(PreviewEntry::Ready(blocks)) if blocks.is_empty() => {
            vec![Line::styled(
                "No messages in this session yet.",
                theme.style(Role::Muted),
            )]
        }
        Some(PreviewEntry::Ready(blocks)) => {
            let mut lines = Vec::new();
            for (index, block) in blocks.iter().enumerate() {
                if index > 0 {
                    lines.push(Line::default());
                }
                match block.role {
                    PreviewRole::User => {
                        for raw in block.text.lines() {
                            lines.push(Line::from(vec![
                                Span::styled(
                                    "▍ ",
                                    theme.style(Role::Accent).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    raw.to_owned(),
                                    theme.style(Role::Text).add_modifier(Modifier::BOLD),
                                ),
                            ]));
                        }
                    }
                    PreviewRole::Assistant => {
                        lines.extend(crate::frontend::tui::markdown::render(
                            &block.text,
                            theme.style(Role::Text),
                            preview_width,
                        ));
                    }
                    PreviewRole::Reasoning => {
                        lines.extend(crate::frontend::tui::markdown::render(
                            &block.text,
                            theme.style(Role::Reasoning),
                            preview_width,
                        ));
                    }
                    PreviewRole::Meta => {
                        for raw in block.text.lines() {
                            lines.push(Line::styled(raw.to_owned(), theme.style(Role::Muted)));
                        }
                    }
                }
            }
            lines
        }
    };
    frame.render_widget(
        Paragraph::new(body_lines).wrap(Wrap { trim: false }),
        transcript_area,
    );
}

fn render_divider(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ResumeState,
    gateway: &ReadyPayload,
    filtered: &[usize],
) {
    let theme = current();
    if let Some(target_id) = state.confirm_delete.as_ref() {
        let label = gateway
            .sessions
            .iter()
            .find(|session| session.session_id == *target_id)
            .map_or_else(|| target_id.to_string(), session_title);
        let prompt = truncate_width(
            &format!("Delete \"{label}\"?  y delete · Esc cancel"),
            usize::from(area.width),
        );
        frame.render_widget(
            Paragraph::new(Line::styled(
                prompt,
                theme.style(Role::Warning).add_modifier(Modifier::BOLD),
            )),
            area,
        );
        return;
    }

    let notice = state
        .notice
        .as_ref()
        .map(|(text, role)| (text.as_str(), *role));
    frame.render_widget(
        Paragraph::new(rule_with_counter(
            area.width,
            notice,
            state.selected,
            filtered.len(),
        )),
        area,
    );
}

fn footer_lines(state: &ResumeState) -> Vec<Line<'static>> {
    let density_label = match state.density {
        Density::Compact => "comfy",
        Density::Comfy => "compact",
    };
    let preview_label = if state.preview_open {
        "hide preview"
    } else {
        "preview"
    };
    let row1 = key_legend(&[
        ("enter", "resume"),
        ("^p", "pin"),
        ("^d", "delete"),
        ("esc", "exit"),
        ("^c", "exit"),
        ("tab", "focus"),
        ("←/→", "option"),
    ]);
    let row2 = key_legend(&[
        ("^o", density_label),
        ("^t", preview_label),
        ("↑/↓", "browse"),
        ("PgUp/PgDn", "page"),
    ]);
    vec![row1, row2]
}
