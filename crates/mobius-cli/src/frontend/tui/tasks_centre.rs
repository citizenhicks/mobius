//! Split-pane Tasks Centre sidebar, toggled with `Esc` (when idle) or `Ctrl-B` (anytime).

use std::collections::{BTreeMap, BTreeSet};

use mobius::backend::checkpoint::ExecutionOutcome;
use mobius_gateway::wire::{BotRecord, SessionActivityState, SessionRecord};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use super::motion;
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::terminal::{
    is_pristine_empty, now_unix_secs, relative_time, session_needs_you, session_title,
    shorten_home, truncate_width,
};
use crate::frontend::theme::{
    CHEVRON, CHEVRON_PREFIX, Role, STATUS_ACTIVE, STATUS_CURRENT, STATUS_IDLE, current,
    key_legend_compact, pad_line, rule_line, session_tint,
};

const DEFAULT_GROUP_LIMIT: usize = 6;
const PINNED_GROUP_KEY: &str = "__pinned__";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TasksFilter {
    #[default]
    All,
    NeedsYou,
}

impl TasksFilter {
    const fn toggle(self) -> Self {
        match self {
            Self::All => Self::NeedsYou,
            Self::NeedsYou => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TasksGroupBy {
    #[default]
    Workspace,
    Bot,
}

impl TasksGroupBy {
    const fn toggle(self) -> Self {
        match self {
            Self::Workspace => Self::Bot,
            Self::Bot => Self::Workspace,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Workspace => "by Workspace",
            Self::Bot => "by Bot",
        }
    }
}

#[derive(Debug)]
pub(super) struct TaskEntry {
    pub(super) session_id: mobius::SessionId,
    pub(super) title: String,
    pub(super) workspace_key: String,
    pub(super) workspace_label: String,
    pub(super) bot_label: String,
    pub(super) pinned: bool,
    pub(super) is_current: bool,
    pub(super) is_current_workspace: bool,
    pub(super) activity_state: SessionActivityState,
    pub(super) needs_you: bool,
    pub(super) attention: u32,
    pub(super) running_commands: u32,
    pub(super) last_outcome: Option<ExecutionOutcome>,
    pub(super) updated_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TasksAction {
    None,
    Close,
    Open(mobius::SessionId),
    SetPinned {
        session_id: mobius::SessionId,
        pinned: bool,
    },
    NewChat,
    OpenResume,
}

#[derive(Debug)]
enum DisplayRow {
    Spacer,
    Header { label: String, count: usize },
    Session { entry: usize, selectable: usize },
    ShowMore { hidden: usize, selectable: usize },
}

#[derive(Debug)]
enum SelectableTarget {
    Session(usize),
    ShowMore(String),
}

#[derive(Debug, Default)]
pub(super) struct TasksCentreState {
    pub(super) open: bool,
    pub(super) filter: TasksFilter,
    pub(super) group_by: TasksGroupBy,
    pub(super) selected: usize,
    pub(super) scroll_lines: usize,
    pub(super) expanded_groups: BTreeSet<String>,
    pub(super) entries: Vec<TaskEntry>,
    pub(super) area: Rect,
    row_hits: Vec<(u16, u16, usize)>,
}

impl TasksCentreState {
    pub(super) fn sync(
        &mut self,
        sessions: &[SessionRecord],
        bots: &[BotRecord],
        current_session_id: Option<&mobius::SessionId>,
        current_workspace_id: Option<&str>,
    ) {
        self.entries = sessions
            .iter()
            .filter(|session| {
                current_session_id == Some(&session.session_id) || !is_pristine_empty(session)
            })
            .map(|session| {
                let is_current = current_session_id == Some(&session.session_id);
                let is_current_workspace = current_workspace_id.is_some()
                    && session.session_context.workspace_id.as_deref() == current_workspace_id;
                let (workspace_key, workspace_label) = match (
                    session.session_context.workspace_id.as_deref(),
                    session.session_context.workspace_label.as_deref(),
                ) {
                    (Some(id), Some(label)) => (id.to_owned(), shorten_home(label)),
                    (Some(id), None) => (id.to_owned(), id.to_owned()),
                    (None, Some(label)) => (label.to_owned(), shorten_home(label)),
                    (None, None) => ("__bot__".to_owned(), "Bot conversations".to_owned()),
                };
                let bot_label = bots
                    .iter()
                    .find(|bot| bot.id == session.session_context.owner_id)
                    .map_or_else(
                        || format!("@{}", session.session_context.owner_id),
                        |bot| format!("@{}", bot.handle),
                    );
                TaskEntry {
                    session_id: session.session_id.share(),
                    title: session_title(session),
                    workspace_key,
                    workspace_label,
                    bot_label,
                    pinned: session.pinned,
                    is_current,
                    is_current_workspace,
                    activity_state: session.activity.state,
                    needs_you: session_needs_you(session),
                    attention: session.activity.attention,
                    running_commands: session.activity.running_commands,
                    last_outcome: session.activity.last_outcome,
                    updated_at: session.updated_at,
                }
            })
            .collect();
        self.clamp_selection();
    }

    pub(super) fn open(&mut self) {
        self.open = true;
        let (_, targets) = self.build_rows();
        if let Some(position) = targets.iter().position(|target| match target {
            SelectableTarget::Session(index) => self
                .entries
                .get(*index)
                .is_some_and(|entry| entry.is_current),
            SelectableTarget::ShowMore(_) => false,
        }) {
            self.selected = position;
        } else {
            self.selected = 0;
        }
        self.clamp_selection();
    }

    pub(super) const fn close(&mut self) {
        self.open = false;
    }

    pub(super) fn has_running(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.activity_state == SessionActivityState::Running)
    }

    pub(super) fn needs_you_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.needs_you).count()
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> TasksAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return TasksAction::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('b' | 'c') => {
                    self.close();
                    TasksAction::Close
                }
                KeyCode::Char('p') => {
                    self.move_selection(-1);
                    TasksAction::None
                }
                KeyCode::Char('n') => {
                    self.move_selection(1);
                    TasksAction::None
                }
                _ => TasksAction::None,
            };
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                TasksAction::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                TasksAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                TasksAction::None
            }
            KeyCode::PageUp => {
                self.move_selection(-5);
                TasksAction::None
            }
            KeyCode::PageDown => {
                self.move_selection(5);
                TasksAction::None
            }
            KeyCode::Home => {
                self.reset_selection();
                TasksAction::None
            }
            KeyCode::End => {
                let (_, targets) = self.build_rows();
                self.selected = targets.len().saturating_sub(1);
                TasksAction::None
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.filter = self.filter.toggle();
                self.reset_selection();
                TasksAction::None
            }
            KeyCode::Char('g') => {
                self.group_by = self.group_by.toggle();
                self.reset_selection();
                TasksAction::None
            }
            KeyCode::Char('p') => self.toggle_pin_selected(),
            KeyCode::Char('n') => {
                self.close();
                TasksAction::NewChat
            }
            KeyCode::Char('/') => {
                self.close();
                TasksAction::OpenResume
            }
            KeyCode::Enter => self.activate_selected(),
            _ => TasksAction::None,
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<(bool, TasksAction)> {
        if !self.open {
            return None;
        }
        let inside = mouse.column >= self.area.x
            && mouse.column < self.area.right()
            && mouse.row >= self.area.y
            && mouse.row < self.area.bottom();
        if !inside {
            return None;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let before = self.selected;
                self.move_selection(-2);
                Some((self.selected != before, TasksAction::None))
            }
            MouseEventKind::ScrollDown => {
                let before = self.selected;
                self.move_selection(2);
                Some((self.selected != before, TasksAction::None))
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .row_hits
                    .iter()
                    .find(|&&(start, end, _)| mouse.row >= start && mouse.row < end)
                    .map(|&(_, _, target)| target);
                if let Some(target) = hit {
                    self.selected = target;
                    let action = self.activate_selected();
                    Some((true, action))
                } else {
                    Some((false, TasksAction::None))
                }
            }
            _ => Some((false, TasksAction::None)),
        }
    }

    fn activate_selected(&mut self) -> TasksAction {
        let (_, targets) = self.build_rows();
        let Some(target) = targets.get(self.selected) else {
            return TasksAction::None;
        };
        match target {
            SelectableTarget::ShowMore(group_key) => {
                self.expanded_groups.insert(group_key.to_owned());
                TasksAction::None
            }
            SelectableTarget::Session(index) => {
                let Some(entry) = self.entries.get(*index) else {
                    return TasksAction::None;
                };
                let action = if entry.is_current {
                    TasksAction::Close
                } else {
                    TasksAction::Open(entry.session_id.share())
                };
                self.close();
                action
            }
        }
    }

    fn toggle_pin_selected(&mut self) -> TasksAction {
        let (_, targets) = self.build_rows();
        let Some(SelectableTarget::Session(index)) = targets.get(self.selected) else {
            return TasksAction::None;
        };
        let Some(entry) = self.entries.get_mut(*index) else {
            return TasksAction::None;
        };
        entry.pinned = !entry.pinned;
        TasksAction::SetPinned {
            session_id: entry.session_id.share(),
            pinned: entry.pinned,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let (_, targets) = self.build_rows();
        if targets.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected
                .saturating_add(delta.unsigned_abs())
                .min(targets.len() - 1)
        };
    }

    const fn reset_selection(&mut self) {
        self.selected = 0;
        self.scroll_lines = 0;
    }

    fn clamp_selection(&mut self) {
        let (_, targets) = self.build_rows();
        if targets.is_empty() {
            self.reset_selection();
        } else {
            self.selected = self.selected.min(targets.len() - 1);
        }
    }

    fn build_rows(&self) -> (Vec<DisplayRow>, Vec<SelectableTarget>) {
        let mut filtered: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| match self.filter {
                TasksFilter::All => true,
                TasksFilter::NeedsYou => entry.needs_you,
            })
            .map(|(index, _)| index)
            .collect();
        filtered.sort_by(|left, right| {
            let (Some(left), Some(right)) = (self.entries.get(*left), self.entries.get(*right))
            else {
                return std::cmp::Ordering::Equal;
            };
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.session_id.cmp(&left.session_id))
        });

        let mut rows = Vec::new();
        let mut targets = Vec::new();

        let (pinned, rest): (Vec<usize>, Vec<usize>) = filtered
            .into_iter()
            .partition(|index| self.entries.get(*index).is_some_and(|entry| entry.pinned));

        if !pinned.is_empty() {
            push_group(
                &mut rows,
                &mut targets,
                "Pinned",
                PINNED_GROUP_KEY,
                &pinned,
                self.expanded_groups.contains(PINNED_GROUP_KEY),
            );
        }

        let mut groups: BTreeMap<String, GroupBucket> = BTreeMap::new();
        for index in rest {
            let Some(entry) = self.entries.get(index) else {
                continue;
            };
            let (key, label, current_workspace) = match self.group_by {
                TasksGroupBy::Workspace => (
                    entry.workspace_key.as_str(),
                    entry.workspace_label.as_str(),
                    entry.is_current_workspace,
                ),
                TasksGroupBy::Bot => (entry.bot_label.as_str(), entry.bot_label.as_str(), false),
            };
            let bucket = groups.entry(key.to_owned()).or_insert_with(|| GroupBucket {
                key: key.to_owned(),
                label: label.to_owned(),
                current_workspace,
                latest_updated_at: entry.updated_at,
                items: Vec::new(),
            });
            bucket.current_workspace |= current_workspace;
            bucket.latest_updated_at = bucket.latest_updated_at.max(entry.updated_at);
            bucket.items.push(index);
        }

        let mut ordered: Vec<GroupBucket> = groups.into_values().collect();
        ordered.sort_by(|left, right| {
            right
                .current_workspace
                .cmp(&left.current_workspace)
                .then_with(|| right.latest_updated_at.cmp(&left.latest_updated_at))
                .then_with(|| left.label.cmp(&right.label))
        });

        for bucket in ordered {
            if !rows.is_empty() {
                rows.push(DisplayRow::Spacer);
            }
            push_group(
                &mut rows,
                &mut targets,
                &bucket.label,
                &bucket.key,
                &bucket.items,
                self.expanded_groups.contains(&bucket.key),
            );
        }

        (rows, targets)
    }
}

struct GroupBucket {
    key: String,
    label: String,
    current_workspace: bool,
    latest_updated_at: i64,
    items: Vec<usize>,
}

fn push_group(
    rows: &mut Vec<DisplayRow>,
    targets: &mut Vec<SelectableTarget>,
    label: &str,
    group_key: &str,
    items: &[usize],
    expanded: bool,
) {
    rows.push(DisplayRow::Header {
        label: label.to_owned(),
        count: items.len(),
    });
    let limit = if expanded {
        items.len()
    } else {
        DEFAULT_GROUP_LIMIT.min(items.len())
    };
    for &entry in items.iter().take(limit) {
        let selectable = targets.len();
        targets.push(SelectableTarget::Session(entry));
        rows.push(DisplayRow::Session { entry, selectable });
    }
    let hidden = items.len().saturating_sub(limit);
    if hidden > 0 {
        let selectable = targets.len();
        targets.push(SelectableTarget::ShowMore(group_key.to_owned()));
        rows.push(DisplayRow::ShowMore { hidden, selectable });
    }
}

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, state: &mut TasksCentreState) {
    render_at(frame, area, state, now_unix_secs());
}

pub(super) fn render_at(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut TasksCentreState,
    now_secs: i64,
) {
    const HEADER: usize = 0;
    const TABS: usize = 1;
    const RULE: usize = 2;
    const LIST: usize = 3;
    const FOOTER: usize = 4;

    state.area = area;
    state.row_hits.clear();
    let theme = current();
    frame.render_widget(Block::default().style(theme.style(Role::Canvas)), area);
    if area.width == 0 || area.height == 0 {
        return;
    }

    let title_width = layout::line_width(&Line::from("Tasks Centre"));
    let inner = layout::horizontal_inset(area, 1, title_width);
    let footer_lines = footer_lines();
    let footer_len = layout::line_count(&footer_lines);

    let mut budget = VerticalBudget::<5>::new(inner.height);
    // 1. Always reserve at least one row for the task list, then header, tabs, primary footer.
    budget.grant(LIST, 1);
    budget.grant(HEADER, 1);
    budget.grant(TABS, 1);
    budget.grant(FOOTER, footer_len.min(1));
    // 2. Complete the two-row task card before adding the divider rule and second footer line.
    budget.grant(LIST, 1);
    budget.grant(RULE, 1);
    budget.grant(FOOTER, footer_len.saturating_sub(1));
    budget.fill(LIST);
    let [header_area, tabs_area, rule_area, list_area, footer_area] = budget.split(inner);

    if !header_area.is_empty() {
        render_header(frame, header_area, state);
    }
    if !tabs_area.is_empty() {
        render_tabs(frame, tabs_area, state);
    }
    if !rule_area.is_empty() {
        frame.render_widget(Paragraph::new(rule_line(rule_area.width)), rule_area);
    }
    if !list_area.is_empty() {
        render_body(frame, list_area, state, now_secs);
    }
    if !footer_area.is_empty() {
        frame.render_widget(Paragraph::new(footer_lines), footer_area);
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &TasksCentreState) {
    let theme = current();
    let width = usize::from(area.width);
    let title = "Tasks Centre";
    let group = format!(" {}", state.group_by.label());
    let key = "g";
    let used = title.len() + group.len() + key.len();
    let mut spans = vec![Span::styled(title, theme.heading())];
    if used < width {
        spans.push(Span::styled(group, theme.style(Role::Muted)));
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
        spans.push(Span::styled(key, theme.style(Role::Muted)));
    } else if title.len() + group.len() <= width {
        spans.push(Span::styled(group, theme.style(Role::Muted)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_tabs(frame: &mut Frame<'_>, area: Rect, state: &TasksCentreState) {
    let theme = current();
    let all_label = format!(" All {} ", state.entries.len());
    let needs = state.needs_you_count();
    let needs_label = format!(" Needs you {needs} ");
    let all_style = theme.pill(state.filter == TasksFilter::All, false);
    let needs_style = if state.filter == TasksFilter::NeedsYou {
        theme.pill(true, false)
    } else if needs > 0 {
        theme.style(Role::Warning).add_modifier(Modifier::BOLD)
    } else {
        theme.style(Role::Muted)
    };
    let mut spans = vec![
        Span::styled(all_label, all_style),
        Span::raw(" "),
        Span::styled(needs_label, needs_style),
    ];
    let used: usize = spans.iter().map(Span::width).sum();
    let width = usize::from(area.width);
    if used + 2 <= width {
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used + 1))));
        spans.push(Span::styled(CHEVRON, theme.style(Role::Muted)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_body(frame: &mut Frame<'_>, area: Rect, state: &mut TasksCentreState, now_secs: i64) {
    let theme = current();
    let (rows, targets) = state.build_rows();
    if targets.is_empty() {
        let message = match state.filter {
            TasksFilter::All => "No sessions yet",
            TasksFilter::NeedsYou => "Nothing needs you right now",
        };
        frame.render_widget(
            Paragraph::new(Line::styled(message, theme.style(Role::Muted))),
            area,
        );
        return;
    }
    state.selected = state.selected.min(targets.len() - 1);

    // Flatten visual lines while recording each selectable item's line span so we can scroll cleanly.
    let width = usize::from(area.width);
    let mut all_lines: Vec<Line<'static>> = Vec::new();
    let mut selectable_spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut selected_bounds: Option<(usize, usize)> = None;

    for row in &rows {
        match row {
            DisplayRow::Spacer => all_lines.push(Line::default()),
            DisplayRow::Header { label, count } => {
                let count_text = format!("  {count}");
                let max_label = width.saturating_sub(count_text.len());
                let name = truncate_width(label, max_label);
                all_lines.push(Line::from(vec![
                    Span::styled(name, theme.style(Role::Muted)),
                    Span::styled(count_text, theme.style(Role::Muted)),
                ]));
            }
            DisplayRow::Session { entry, selectable } => {
                let Some(item) = state.entries.get(*entry) else {
                    continue;
                };
                let start_line = all_lines.len();
                let is_selected = *selectable == state.selected;
                push_task_card(&mut all_lines, item, is_selected, width, now_secs);
                let end_line = all_lines.len();
                selectable_spans.push((start_line, end_line, *selectable));
                if is_selected {
                    selected_bounds = Some((start_line, end_line));
                }
            }
            DisplayRow::ShowMore { hidden, selectable } => {
                let start_line = all_lines.len();
                let is_selected = *selectable == state.selected;
                let label = format!("Show more ({hidden})");
                let line = if is_selected {
                    let mut spans = vec![
                        Span::styled(format!("{CHEVRON}   "), theme.selection_bar()),
                        Span::styled(
                            truncate_width(&label, width.saturating_sub(4)),
                            theme.selection_bar(),
                        ),
                    ];
                    pad_line(&mut spans, width, theme.selection_bar());
                    Line::from(spans)
                } else {
                    Line::styled(
                        format!("    {}", truncate_width(&label, width.saturating_sub(4))),
                        theme.style(Role::Muted),
                    )
                };
                all_lines.push(line);
                let end_line = all_lines.len();
                selectable_spans.push((start_line, end_line, *selectable));
                if is_selected {
                    selected_bounds = Some((start_line, end_line));
                }
            }
        }
    }

    let view_height = usize::from(area.height);
    let max_scroll = all_lines.len().saturating_sub(view_height);
    if let Some((sel_start, sel_end)) = selected_bounds {
        if sel_start < state.scroll_lines {
            state.scroll_lines = sel_start;
        } else if sel_end > state.scroll_lines + view_height {
            state.scroll_lines = sel_end.saturating_sub(view_height);
        }
    }
    state.scroll_lines = state.scroll_lines.min(max_scroll);

    let scroll = state.scroll_lines;
    for (start_line, end_line, selectable) in selectable_spans {
        if end_line <= scroll || start_line >= scroll + view_height {
            continue;
        }
        let rel_start = start_line.saturating_sub(scroll);
        let rel_end = end_line.saturating_sub(scroll).min(view_height);
        let y_start = area
            .y
            .saturating_add(u16::try_from(rel_start).unwrap_or(u16::MAX));
        let y_end = area
            .y
            .saturating_add(u16::try_from(rel_end).unwrap_or(u16::MAX));
        state.row_hits.push((y_start, y_end, selectable));
    }

    let visible: Vec<Line<'static>> = all_lines
        .into_iter()
        .skip(scroll)
        .take(view_height)
        .collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn push_task_card(
    lines: &mut Vec<Line<'static>>,
    entry: &TaskEntry,
    selected: bool,
    width: usize,
    now_secs: i64,
) {
    let theme = current();
    let chevron = if selected { CHEVRON_PREFIX } else { "  " };
    let (glyph, glyph_role) = status_glyph(entry);
    let prefix_width = 4; // "› ○ "
    let title = truncate_width(&entry.title, width.saturating_sub(prefix_width));

    let mut line1 = if selected {
        vec![
            Span::styled(chevron, theme.selection_bar()),
            Span::styled(format!("{glyph} "), theme.selection_bar()),
            Span::styled(title, theme.selection_bar()),
        ]
    } else {
        vec![
            Span::styled(chevron, theme.style(Role::Muted)),
            Span::styled(format!("{glyph} "), theme.style(glyph_role)),
            Span::styled(title, theme.style(session_tint(&entry.session_id))),
        ]
    };
    if selected {
        pad_line(&mut line1, width, theme.selection_bar());
    }
    lines.push(Line::from(line1));

    let subtitle = task_subtitle(entry, now_secs, width.saturating_sub(prefix_width));
    let mut line2 = if selected {
        vec![
            Span::styled("    ", theme.selection_bar_muted()),
            Span::styled(subtitle, theme.selection_bar_muted()),
        ]
    } else {
        let role = if entry.needs_you {
            Role::Warning
        } else if entry.activity_state == SessionActivityState::Running {
            Role::Accent
        } else {
            Role::Muted
        };
        vec![Span::raw("    "), Span::styled(subtitle, theme.style(role))]
    };
    if selected {
        pad_line(&mut line2, width, theme.selection_bar_muted());
    }
    lines.push(Line::from(line2));
}

fn status_glyph(entry: &TaskEntry) -> (&'static str, Role) {
    match entry.activity_state {
        SessionActivityState::Running => (motion::spinner(), Role::Accent),
        SessionActivityState::AwaitingApproval => (STATUS_ACTIVE, Role::Warning),
        SessionActivityState::Idle => {
            if entry.needs_you {
                (STATUS_ACTIVE, Role::Warning)
            } else if entry.last_outcome == Some(ExecutionOutcome::Failed) {
                (STATUS_ACTIVE, Role::Error)
            } else if entry.is_current {
                (STATUS_CURRENT, Role::Info)
            } else {
                (STATUS_IDLE, Role::Muted)
            }
        }
    }
}

fn task_subtitle(entry: &TaskEntry, now_secs: i64, budget: usize) -> String {
    let status = match entry.activity_state {
        SessionActivityState::Running => {
            if entry.running_commands > 0 {
                format!("Running · {} cmd", entry.running_commands)
            } else {
                "Running".to_owned()
            }
        }
        SessionActivityState::AwaitingApproval => "Needs approval".to_owned(),
        SessionActivityState::Idle => {
            if entry.attention > 0 {
                format!("Needs you · {}", entry.attention)
            } else if entry.last_outcome == Some(ExecutionOutcome::Failed) {
                "Failed".to_owned()
            } else if entry.is_current {
                "Current".to_owned()
            } else {
                "Inactive".to_owned()
            }
        }
    };
    let age = relative_time(entry.updated_at, now_secs);
    let combined = format!("{status} · {age}");
    if Line::from(combined.as_str()).width() <= budget {
        combined
    } else {
        truncate_width(&status, budget)
    }
}

fn footer_lines() -> Vec<Line<'static>> {
    let row1 = key_legend_compact(&[("enter", "open"), ("esc", "back"), ("↑/↓", "move")]);
    let row2 = key_legend_compact(&[
        ("tab", "filter"),
        ("g", "group"),
        ("p", "pin"),
        ("/", "find"),
    ]);
    vec![row1, row2]
}
