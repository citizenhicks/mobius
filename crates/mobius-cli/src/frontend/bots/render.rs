use mobius::protocol::ModelStepContentPhase;
use mobius_gateway::wire::{BotRecord, ReadyPayload, RoutineScheduleKind, TranscriptItemContent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, ListState, Paragraph, Wrap};
use std::borrow::Cow;

use super::form::{BotFormMode, Form, RoutineForm};
use super::state::{
    BOT_ROWS, BotRow, BotsState, Confirmation, Page, routine_run_label, runs_for_routine,
    sessions_for_bot,
};
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::terminal_text;
use crate::frontend::theme::{
    CHEVRON, PAGE_WIDTH_WIDE, Role, adaptive_panel, brand_header, current, key_legend_compact,
    selectable_list,
};

pub(super) fn render(frame: &mut ratatui::Frame<'_>, state: &BotsState, gateway: &ReadyPayload) {
    const HEADER: usize = 0;
    const BODY: usize = 1;
    const NOTICE: usize = 2;
    const FOOTER: usize = 3;

    let theme = current();
    let area = crate::frontend::terminal::page_canvas(frame, PAGE_WIDTH_WIDE);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let header_lines = vec![
        brand_header("Bots"),
        Line::styled(
            format!("  {}", terminal_text(&gateway.machine_name)),
            theme.style(Role::Muted),
        ),
    ];
    let notice_content = notice_content(state);
    let notice_len = notice_content.as_ref().map_or(0, |(text, _)| {
        let count = Paragraph::new(text.as_ref())
            .wrap(Wrap { trim: false })
            .line_count(area.width.max(1));
        u16::try_from(count).unwrap_or(u16::MAX)
    });
    let footer_line = footer_line(state);
    let header_len = layout::line_count(&header_lines);

    let mut budget = VerticalBudget::<4>::new(area.height);
    budget.grant(BODY, 1);
    budget.grant(NOTICE, notice_len.min(1));
    budget.grant(HEADER, header_len.min(1));
    budget.grant(FOOTER, 1);
    budget.grant(BODY, layout::panel_min_height().saturating_sub(1));
    budget.grant(NOTICE, notice_len.saturating_sub(1));
    budget.grant(HEADER, header_len.saturating_sub(1));
    budget.fill(BODY);
    let [header, body, notice, footer] = budget.split(area);

    if !header.is_empty() {
        frame.render_widget(Paragraph::new(header_lines), header);
    }
    if !body.is_empty() {
        if let Some(form) = &state.form {
            render_form(frame, body, form);
        } else {
            match &state.page {
                Page::Root => render_root(frame, body, state, gateway),
                Page::Bot(id) => render_bot(frame, body, state, gateway, id),
                Page::Conversations(id) => render_conversations(frame, body, state, gateway, id),
                Page::Routines(id) => render_routines(frame, body, state, gateway, id),
                Page::Routine { routine_id, .. } => render_routine(frame, body, state, routine_id),
                Page::Runs { routine_id, .. } => render_runs(frame, body, state, routine_id),
                Page::Run { .. } => render_run(frame, body, state),
            }
        }
    }
    if !notice.is_empty()
        && let Some((text, role)) = notice_content
    {
        frame.render_widget(
            Paragraph::new(text)
                .style(theme.style(role))
                .wrap(Wrap { trim: false }),
            notice,
        );
    }
    if !footer.is_empty() {
        frame.render_widget(Paragraph::new(footer_line), footer);
    }
}

fn render_form(frame: &mut ratatui::Frame<'_>, area: Rect, form: &Form) {
    let (title, mut lines, error) = match form {
        Form::Bot(form) => {
            let title = match form.mode {
                BotFormMode::Create => "Create Bot",
                BotFormMode::Update { .. } => "Edit Bot",
            };
            let mut lines = vec![
                form_line("Name", &form.name.value, form.row == 0),
                form_line("Description", &form.description.value, form.row == 1),
            ];
            if let Some(prompt) = &form.prompt {
                lines.push(form_line("System prompt", "", form.row == 2));
                let role = if form.row == 2 {
                    Role::Selection
                } else {
                    Role::Text
                };
                lines.extend(
                    terminal_text(&prompt.value)
                        .split('\n')
                        .map(|line| Line::styled(format!("  {line}"), current().style(role))),
                );
            }
            lines.push(choice_line("Save", form.row == form.save_row()));
            (
                title,
                lines,
                form.error
                    .as_deref()
                    .or(form.name.error.as_deref())
                    .or(form.description.error.as_deref())
                    .or_else(|| {
                        form.prompt
                            .as_ref()
                            .and_then(|prompt| prompt.error.as_deref())
                    }),
            )
        }
        Form::Routine(form) => {
            let save_row = RoutineForm::SAVE_ROW;
            let mut lines = vec![
                form_line("Workspace", &form.workspace.value, form.row == 0),
                form_line("Instructions", &form.instructions.value, form.row == 1),
                choice_line(
                    &if form.schedule_enabled {
                        format!("Schedule · {}", schedule_kind_label(form.schedule_kind))
                    } else {
                        "Event bindings · edit a timer to add scheduling".into()
                    },
                    form.row == 2,
                ),
                form_line(
                    schedule_value_label(form.schedule_kind),
                    &form.schedule_value.value,
                    form.row == 3,
                ),
                form_line("Time zone (cron)", &form.time_zone.value, form.row == 4),
                form_line(
                    "Ends at (Unix, optional)",
                    &form.ends_at.value,
                    form.row == 5,
                ),
            ];
            lines.push(form_line(
                "Answer in (bot, run, or chat <ID>)",
                &form.answer_in.value,
                form.row == 6,
            ));
            lines.push(choice_line("Save automation", form.row == save_row));
            let field_error = [
                &form.workspace,
                &form.instructions,
                &form.schedule_value,
                &form.time_zone,
                &form.ends_at,
                &form.answer_in,
            ]
            .into_iter()
            .find_map(|field| field.error.as_deref());
            (
                if form.is_update() {
                    "Edit automation"
                } else {
                    "Create automation"
                },
                lines,
                form.error.as_deref().or(field_error),
            )
        }
    };
    if let Some(error) = error {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            terminal_text(error),
            current().style(Role::Error),
        ));
    }
    let block = panel(title, area);
    let inner = block.inner(area);
    let cursor_line = match form {
        Form::Bot(bot) if bot.row < 2 => Some(bot.row),
        Form::Bot(bot) if bot.row == 2 && bot.prompt.is_some() => Some(
            lines
                .len()
                .saturating_sub(if error.is_some() { 4 } else { 2 }),
        ),
        Form::Routine(routine) if matches!(routine.row, 0 | 1 | 3..=6) => Some(routine.row),
        _ => None,
    };
    let scroll = if matches!(form, Form::Bot(bot) if bot.row >= 2) {
        layout::wrapped_line_count(&lines, inner.width.max(1)).saturating_sub(inner.height)
    } else {
        0
    };
    if let Some(target_line) = cursor_line {
        layout::set_paragraph_line_end_cursor(frame, inner, &lines, target_line, scroll);
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block)
            .scroll((scroll, 0)),
        area,
    );
}

fn form_line(label: &str, value: &str, focused: bool) -> Line<'static> {
    let role = if focused { Role::Selection } else { Role::Text };
    let value = crate::frontend::terminal::terminal_line(value);
    Line::styled(
        format!("{} {label}: {value}", if focused { CHEVRON } else { " " }),
        current().style(role),
    )
}

fn choice_line(label: &str, focused: bool) -> Line<'static> {
    Line::styled(
        format!(
            "{} {}",
            if focused { CHEVRON } else { " " },
            terminal_text(label)
        ),
        current().style(if focused { Role::Selection } else { Role::Text }),
    )
}

const fn schedule_kind_label(kind: RoutineScheduleKind) -> &'static str {
    match kind {
        RoutineScheduleKind::Once => "once",
        RoutineScheduleKind::Interval => "interval",
        RoutineScheduleKind::Cron => "cron",
    }
}

const fn schedule_value_label(kind: RoutineScheduleKind) -> &'static str {
    match kind {
        RoutineScheduleKind::Once => "Run at (Unix)",
        RoutineScheduleKind::Interval => "Every seconds",
        RoutineScheduleKind::Cron => "Cron expression",
    }
}

fn render_root(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &BotsState,
    gateway: &ReadyPayload,
) {
    let theme = current();
    let rows = gateway.bots.iter().map(|bot| {
        Line::from(format!(
            " @{} · {}",
            terminal_text(&bot.handle),
            terminal_text(&bot.name)
        ))
    });
    let mut list_state =
        ListState::default().with_selected((!gateway.bots.is_empty()).then_some(state.selected));
    let [catalog, details] =
        Layout::vertical([Constraint::Percentage(45), Constraint::Min(0)]).areas(area);
    let frame_block = Block::bordered();
    let split_fits =
        frame_block.inner(catalog).height >= 1 && frame_block.inner(details).height >= 1;
    if split_fits {
        frame.render_stateful_widget(
            selectable_list(rows).block(panel("Bots", catalog)),
            catalog,
            &mut list_state,
        );
        let lines = gateway.bots.get(state.selected).map_or_else(
            || vec![Line::styled("No Bots", theme.style(Role::Muted))],
            |bot| bot_details(bot, state, gateway),
        );
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(panel("Details", details)),
            details,
        );
    } else {
        frame.render_stateful_widget(
            selectable_list(rows).block(panel("Bots", area)),
            area,
            &mut list_state,
        );
    }
}

fn bot_details(bot: &BotRecord, state: &BotsState, gateway: &ReadyPayload) -> Vec<Line<'static>> {
    let theme = current();
    let chats = sessions_for_bot(gateway, &bot.id).len();
    let routines = state
        .routines
        .iter()
        .filter(|routine| routine.bot_id == bot.id)
        .count();
    vec![
        Line::styled(
            format!(
                "{} · @{}",
                terminal_text(&bot.name),
                terminal_text(&bot.handle)
            ),
            theme.subheading(),
        ),
        Line::styled(terminal_text(&bot.description), theme.style(Role::Text)),
        Line::styled(
            format!(
                "runs on: {}",
                terminal_text(&super::bot_runtime(bot, gateway))
            ),
            theme.style(Role::Muted),
        ),
        Line::styled(
            format!("{chats} conversations · {routines} automations"),
            theme.style(Role::Muted),
        ),
    ]
}

fn render_bot(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &BotsState,
    gateway: &ReadyPayload,
    bot_id: &str,
) {
    let Some(bot) = gateway.bots.iter().find(|bot| *bot.id == *bot_id) else {
        return;
    };
    let rows = BOT_ROWS;
    let chats = sessions_for_bot(gateway, bot_id).len();
    let routines = state
        .routines
        .iter()
        .filter(|routine| *routine.bot_id == *bot_id)
        .count();
    let lines = rows.iter().map(|row| match row {
        BotRow::Identity => Line::from(" Identity & system prompt"),
        BotRow::Model => Line::from(" Model & reasoning"),
        BotRow::Capabilities => Line::from(" Capabilities"),
        BotRow::Conversation => Line::from(" Bot conversation"),
        BotRow::Conversations => Line::from(format!(" Conversations · {chats}")),
        BotRow::Routines => Line::from(format!(" Automations · {routines}")),
    });
    render_list_page(
        frame,
        area,
        &format!(
            "{} · @{}",
            terminal_text(&bot.name),
            terminal_text(&bot.handle)
        ),
        lines,
        rows.len(),
        state.selected,
    );
}

fn render_conversations(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &BotsState,
    gateway: &ReadyPayload,
    bot_id: &str,
) {
    let sessions = sessions_for_bot(gateway, bot_id);
    let rows = sessions.iter().map(|session| {
        let title = session
            .title
            .as_deref()
            .or(session.first_user_message.as_deref())
            .unwrap_or(&session.session_id);
        Line::from(format!(
            " {} · {}",
            terminal_text(title),
            terminal_text(
                session
                    .session_context
                    .workspace_label
                    .as_deref()
                    .unwrap_or("workspace unavailable")
            )
        ))
    });
    render_list_page(
        frame,
        area,
        "Conversations",
        rows,
        sessions.len(),
        state.selected,
    );
}

fn render_routines(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    state: &BotsState,
    _gateway: &ReadyPayload,
    bot_id: &str,
) {
    let routines = state
        .routines
        .iter()
        .filter(|routine| *routine.bot_id == *bot_id)
        .collect::<Vec<_>>();
    let rows = routines.iter().map(|routine| {
        Line::from(format!(
            " {} · {}",
            if routine.enabled && !routine.finished {
                "●"
            } else {
                "○"
            },
            terminal_text(&routine.instructions)
        ))
    });
    render_list_page(
        frame,
        area,
        "Automations",
        rows,
        routines.len(),
        state.selected,
    );
}

fn render_routine(frame: &mut ratatui::Frame<'_>, area: Rect, state: &BotsState, routine_id: &str) {
    let Some(routine) = state
        .routines
        .iter()
        .find(|routine| *routine.id == *routine_id)
    else {
        return;
    };
    let runs = state
        .runs
        .iter()
        .filter(|run| *run.routine_id == *routine_id)
        .count();
    let rows = [
        Line::from(" Edit settings"),
        Line::from(if routine.enabled {
            " Disable"
        } else {
            " Enable"
        }),
        Line::from(" Run now"),
        Line::from(format!(" Run history · {runs}")),
    ];
    let length = rows.len();
    render_list_page(
        frame,
        area,
        &terminal_text(&routine.instructions),
        rows.into_iter(),
        length,
        state.selected,
    );
}

fn render_runs(frame: &mut ratatui::Frame<'_>, area: Rect, state: &BotsState, routine_id: &str) {
    let runs = runs_for_routine(&state.runs, routine_id);
    let rows = runs.iter().map(|run| {
        let message = run
            .message
            .as_deref()
            .map_or_default(|message| format!(" · {}", terminal_text(message)));
        Line::from(format!(" {}{message}", routine_run_label(run)))
    });
    render_list_page(
        frame,
        area,
        "Automation runs",
        rows,
        runs.len(),
        state.selected,
    );
}

fn render_run(frame: &mut ratatui::Frame<'_>, area: Rect, state: &BotsState) {
    let Some(preview) = &state.preview else {
        frame.render_widget(
            Paragraph::new("Loading run…").block(panel("Automation run", area)),
            area,
        );
        return;
    };
    let mut lines = vec![
        Line::styled(
            routine_run_label(&preview.run),
            current().style(Role::AccentStrong),
        ),
        Line::styled(
            terminal_text(&preview.routine.workspace.display().to_string()),
            current().style(Role::Muted),
        ),
        Line::from(""),
    ];
    for item in &preview.page.items {
        let text: Cow<'_, str> = match &item.content {
            TranscriptItemContent::Block { block, .. } => super::super::block_text(block).into(),
            TranscriptItemContent::Message { message } => format!("› {}", message.text).into(),
            TranscriptItemContent::Assistant {
                phase: ModelStepContentPhase::FinalAnswer,
                text,
                ..
            } => Cow::Borrowed(text),
            _ => continue,
        };
        lines.extend(
            terminal_text(&text)
                .lines()
                .map(|line| Line::from(line.to_owned())),
        );
    }
    if preview.page.items.is_empty() {
        lines.push(Line::styled(
            "No transcript records",
            current().style(Role::Muted),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel("Automation run", area))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_list_page<'a>(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    title: &str,
    rows: impl Iterator<Item = Line<'a>>,
    length: usize,
    selected: usize,
) {
    let mut list_state = ListState::default().with_selected((length > 0).then_some(selected));
    frame.render_stateful_widget(
        selectable_list(rows)
            .block(panel(title, area))
            .scroll_padding(1),
        area,
        &mut list_state,
    );
}

fn notice_content(state: &BotsState) -> Option<(Cow<'_, str>, Role)> {
    if let Some(confirmation) = &state.confirmation {
        Some((confirmation_text(confirmation).into(), Role::Warning))
    } else if let Some(pending) = &state.pending {
        Some((format!("{}…", pending.label).into(), Role::Muted))
    } else {
        state
            .notice
            .as_ref()
            .map(|notice| (Cow::Borrowed(notice.text.as_str()), notice.role))
    }
}

fn confirmation_text(confirmation: &Confirmation) -> String {
    match confirmation {
        Confirmation::Bot { handle, .. } => {
            format!("Delete @{handle} plus every owned conversation, automation, and run? y/n")
        }
        Confirmation::Routine { label, .. } => {
            format!("Delete automation `{}`? y/n", terminal_text(label))
        }
        Confirmation::Run { label, .. } => {
            format!(
                "Delete automation run `{}` and its transcript? y/n",
                terminal_text(label)
            )
        }
    }
}

fn footer_line(state: &BotsState) -> Line<'static> {
    if matches!(state.form, Some(Form::Bot(_))) {
        return key_legend_compact(&[
            ("tab", "select"),
            ("ctrl+u", "clear"),
            ("shift+enter", "newline"),
            ("ctrl+s", "save"),
            ("esc", "cancel"),
        ]);
    }
    if state.form.is_some() {
        return key_legend_compact(&[
            ("tab/↑↓", "select"),
            ("type", "edit"),
            ("enter", "continue/save"),
            ("esc", "cancel"),
        ]);
    }
    if state.confirmation.is_some() {
        return key_legend_compact(&[("y", "confirm"), ("n", "cancel")]);
    }
    match state.page {
        Page::Root => key_legend_compact(&[
            ("↑↓", "select"),
            ("enter", "open"),
            ("n", "new"),
            ("e", "edit identity"),
            ("x", "delete"),
            ("esc", "back"),
        ]),
        Page::Bot(_) => key_legend_compact(&[
            ("↑↓", "select"),
            ("enter", "open"),
            ("e", "edit identity/prompt"),
            ("esc", "back"),
        ]),
        Page::Conversations(_) => {
            key_legend_compact(&[("↑↓", "select"), ("enter", "open"), ("esc", "back")])
        }
        Page::Routines(_) => key_legend_compact(&[
            ("↑↓", "select"),
            ("n", "new"),
            ("enter", "open"),
            ("e", "edit"),
            ("space", "enable"),
            ("r", "run"),
            ("x", "delete"),
        ]),
        Page::Routine { .. } => key_legend_compact(&[
            ("↑↓", "select"),
            ("enter", "open"),
            ("e", "edit"),
            ("space", "enable"),
            ("r", "run"),
            ("esc", "back"),
        ]),
        Page::Runs { .. } => key_legend_compact(&[
            ("↑↓", "select"),
            ("enter", "inspect"),
            ("x", "delete"),
            ("esc", "back"),
        ]),
        Page::Run { .. } => key_legend_compact(&[("esc", "back")]),
    }
}

fn panel(title: impl Into<String>, area: Rect) -> ratatui::widgets::Block<'static> {
    adaptive_panel(title, false, area)
}
