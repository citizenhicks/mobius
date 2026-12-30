use std::collections::VecDeque;
use std::sync::Arc;

use diffy::Line as DiffLine;
use diffy::Patch;
use mobius::protocol::unified_diff_files;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Padding, Paragraph, Wrap};

use super::{
    BACKGROUND_COMMAND_LABEL, PreviewContent, RenderedTranscript, TranscriptEntry, TranscriptTone,
    TuiState, attachment_label, background_commands, cards, dither, highlight, markdown, motion,
};
use crate::frontend::catalog::{MenuItem, UiCatalog, background_jobs, is_background_jobs};
use crate::frontend::dashboard::render_capability_overlay;
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::popup;
use crate::frontend::terminal::{borrow_line, terminal_text, truncate_width};
use crate::frontend::theme::{
    CHEVRON_PREFIX, DOTTED_BORDER, LOGO_LINE, MESSAGE_INSET, POPUP_HEIGHT_PCT, POPUP_WIDTH_PCT,
    PREVIEW_POPUP_HEIGHT_PCT, PREVIEW_POPUP_WIDTH_PCT, RULE_V, Role, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_SPLIT_WIDTH, SIDEBAR_MIN_WIDTH, current, key_legend, pad_line, page_title,
    render_vertical_rule, rule_line, rule_with_counter,
};
use mobius::protocol::{
    ActiveMessageDelivery, FrontendBlockFormat, FrontendBlockRole, FrontendSlot, FrontendTone,
    FrontendWidget,
};

const MAX_MENU_ROWS: usize = 6;
const COMPOSER_PROMPT: &str = "» ";
const AGENT_MARKER: &str = "• ";
/// A finished tool row, and one that failed.
const DONE_MARKER: &str = "■ ";
const FAILED_MARKER: &str = "✕ ";
/// Your messages lead with this bar instead of their stored "› " prefix.
const USER_BAR: &str = "▍ ";
const USER_PREFIX: &str = "› ";
const WELCOME_MIN_TEXT_WIDTH: usize = 24;
const WELCOME_RULE_WIDTH: u16 = 64;
/// Columns of the sweeping loader at the start of the activity row.
const LOADER_COLUMNS: u16 = 8;
/// The narrowest step label worth keeping the key hints beside.
const MIN_ACTIVITY_LABEL_WIDTH: usize = 12;

pub(super) fn render(frame: &mut Frame<'_>, state: &mut TuiState, catalog: &UiCatalog) {
    render_with_floor(frame, state, catalog, 0, false);
}

pub(super) fn render_inline(
    frame: &mut Frame<'_>,
    state: &mut TuiState,
    catalog: &UiCatalog,
    committed_serial: u64,
) {
    render_with_floor(frame, state, catalog, committed_serial, true);
}

/// Computes the compact inline viewport height needed for the live composer, active menus/cards,
/// and any uncommitted streaming entries (expanding to full screen while a modal overlay is open).
pub(super) fn inline_desired_height(
    state: &mut TuiState,
    catalog: &UiCatalog,
    width: u16,
    max_height: u16,
    committed_serial: u64,
) -> u16 {
    let max_h = max_height.max(1);
    if state.picker.is_some()
        || state.preview.is_some()
        || state.capability_overlay.is_some()
        || state.tasks_centre.open
        || state.editor.is_some()
    {
        return max_h;
    }

    let sample_area = Rect::new(0, 0, width.max(1), max_h);
    let sample_block = composer_block(state, sample_area);
    let border_v = layout::block_vertical_overhead(&sample_block);
    let (input_text, cursor_byte) = composer_text(state);
    let inner_width = sample_block.inner(sample_area).width.max(1);
    let wrapped = layout::wrap_input(&input_text, cursor_byte, inner_width);
    let composer_h = 1_u16
        .saturating_add(if max_h >= 4 { border_v } else { 0 })
        .saturating_add(wrapped.line_count().saturating_sub(1).min(max_h / 3));

    let active_header = u16::from(has_active_header(state));
    let footer_h = u16::from(max_h >= 7);

    let reference_suggestions = state
        .reference_suggestions(catalog)
        .map(|(_, matches)| matches.len());
    let slash_suggestions = reference_suggestions
        .is_none()
        .then(|| state.slash_suggestions(catalog))
        .flatten();
    let menu_h = reference_suggestions
        .or_else(|| slash_suggestions.as_ref().map(Vec::len))
        .map_or(0, |len| {
            u16::try_from(len.clamp(1, MAX_MENU_ROWS)).unwrap_or(0)
        });

    let card_h = if let Some(request) = state.approval() {
        layout::line_count(&cards::approval_card_lines(
            state,
            request,
            width,
            max_h / 2,
        ))
    } else if let Some(question) = state.inline_question() {
        layout::line_count(&cards::question_card_lines(
            state,
            question,
            width,
            max_h / 2,
        ))
    } else {
        0
    };

    let live_entries = state
        .transcript
        .iter()
        .filter(|entry| entry.serial > committed_serial)
        .count();
    let mut live_tail = Vec::new();
    append_live_decorations(&mut live_tail, state, live_entries > 0);
    let live_rows = if live_entries > 0 || !live_tail.is_empty() {
        let mut count = layout::wrapped_line_count(&live_tail, width);
        for entry in state
            .transcript
            .iter()
            .filter(|entry| entry.serial > committed_serial)
        {
            count = count.saturating_add(state.reader.entry_row_count(entry, width));
        }
        count.min((max_h / 2).max(2))
    } else if committed_serial == 0 && state.transcript.is_empty() {
        let welcome_h = layout::line_count(&welcome_lines(state, width, max_h.min(6)));
        welcome_h.min(max_h.saturating_sub(composer_h + footer_h))
    } else {
        0
    };

    live_rows
        .saturating_add(card_h)
        .saturating_add(menu_h)
        .saturating_add(active_header)
        .saturating_add(composer_h)
        .saturating_add(footer_h)
        .clamp(1, max_h)
}

fn render_with_floor(
    frame: &mut Frame<'_>,
    state: &mut TuiState,
    catalog: &UiCatalog,
    committed_serial: u64,
    inline_mode: bool,
) {
    const TRANSCRIPT: usize = 0;
    const CARD: usize = 1;
    const MENU: usize = 2;
    const HEADER: usize = 3;
    const COMPOSER: usize = 4;
    const FOOTER: usize = 5;

    let theme = current();
    let total_area = frame.area();
    frame.render_widget(
        Block::default().style(theme.style(Role::Canvas)),
        total_area,
    );
    let modal_open =
        state.picker.is_some() || state.preview.is_some() || state.capability_overlay.is_some();
    let Some(chat_area) = resolve_chat_area(frame, state, total_area, modal_open) else {
        return;
    };
    let editor_focused = state.editor_focused() && !modal_open;
    let reference_suggestions =
        (state.picker.is_none() && !state.tasks_centre.open && !editor_focused)
            .then(|| {
                state
                    .reference_suggestions(catalog)
                    .map(|(_, matches)| matches.len())
            })
            .flatten();
    let slash_suggestions = (state.picker.is_none()
        && !state.tasks_centre.open
        && !editor_focused
        && reference_suggestions.is_none())
    .then(|| state.slash_suggestions(catalog))
    .flatten();
    let total_h = chat_area.height;
    if total_h == 0 || chat_area.width == 0 {
        return;
    }
    let menu_desired = reference_suggestions
        .or_else(|| slash_suggestions.as_ref().map(Vec::len))
        .map_or(0, |length| {
            u16::try_from(length.clamp(1, MAX_MENU_ROWS)).unwrap_or(0)
        });
    let (input_text, cursor_byte) = composer_text(state);
    let sample_block = composer_block(state, chat_area);
    let border_v = layout::block_vertical_overhead(&sample_block);
    let mut budget = VerticalBudget::<6>::new(total_h);

    // 1. Composer minimum: 1 active input row plus frame chrome measured from Block::inner().
    budget.grant(COMPOSER, 1);
    let composer_bordered = budget.grant_all(COMPOSER, border_v);

    // 2. Reserve at least 1 transcript row above the composer (skipped in compact inline mode
    //    once all prior messages have already been committed into native terminal scrollback).
    let has_uncommitted = state
        .transcript
        .iter()
        .any(|entry| entry.serial > committed_serial);
    let needs_inline_welcome = inline_mode && committed_serial == 0 && state.transcript.is_empty();
    let has_live_tails = state
        .visible_transcript_tails(std::time::Instant::now())
        .next()
        .is_some();
    if !inline_mode || has_uncommitted || has_live_tails || needs_inline_welcome {
        budget.grant(TRANSCRIPT, 1);
    }

    // 3. Reserve essential rows for active decision cards or completion menus before optional
    //    single-line chrome so interactive prompts stay usable on short terminals.
    let has_card = state.approval().is_some() || state.inline_question().is_some();
    if has_card {
        budget.grant(CARD, 2);
    }
    if menu_desired > 0 {
        budget.grant(MENU, 1);
    }

    // 4. Urgent status headers (working, approval, disconnect, warning) always take a row;
    //    the idle hint header and footer yield rows back to the transcript on short viewports
    //    (such as mobile screens with an on-screen keyboard open).
    let active_header = has_active_header(state);
    if active_header {
        budget.grant(HEADER, 1);
    }
    if budget.remaining() >= 2 {
        budget.grant(FOOTER, 1);
    }
    if !active_header && !inline_mode && budget.remaining() >= 7 {
        budget.grant(HEADER, 1);
    }

    // 5. Wrap draft text once against the real inner width so rendered glyphs and the hardware
    //    cursor position stay cell-exact, capping multiline growth at half of remaining space.
    let composer_measure = Rect::new(0, 0, chat_area.width, budget.granted(COMPOSER));
    let inner_width = if composer_bordered {
        sample_block.inner(composer_measure).width
    } else {
        composer_measure.width
    };
    let wrapped_input = layout::wrap_input(&input_text, cursor_byte, inner_width);
    let extra_draft = wrapped_input.line_count().saturating_sub(1);
    budget.grant(COMPOSER, extra_draft.min(budget.remaining() / 2));

    // 6. Expand completion menus and active decision cards up to their measured content heights,
    //    returning any unused rows to the transcript.
    if menu_desired > 0 {
        let extra_menu = menu_desired.saturating_sub(budget.granted(MENU));
        budget.grant(MENU, extra_menu);
    }
    let card_lines = if has_card {
        let card_limit = budget.granted(CARD).saturating_add(budget.remaining());
        let lines = if let Some(request) = state.approval() {
            cards::approval_card_lines(state, request, chat_area.width, card_limit)
        } else if let Some(question) = state.inline_question() {
            cards::question_card_lines(state, question, chat_area.width, card_limit)
        } else {
            Vec::new()
        };
        let actual_height = layout::line_count(&lines).min(card_limit);
        let granted = budget.granted(CARD);
        if actual_height > granted {
            budget.grant(CARD, actual_height - granted);
        } else {
            budget.shrink(CARD, actual_height);
        }
        lines
    } else {
        Vec::new()
    };
    budget.fill(TRANSCRIPT);

    let [
        transcript_area,
        card_area,
        menu_area,
        header_area,
        composer_area,
        footer_area,
    ] = budget.split(chat_area);
    let block = composer_bordered.then_some(sample_block);

    render_transcript(frame, state, transcript_area, committed_serial);
    if !card_area.is_empty() {
        frame.render_widget(Paragraph::new(card_lines), card_area);
    }
    if !menu_area.is_empty() {
        if reference_suggestions.is_some()
            && let Some((_, _, suggestions)) = &state.reference_cache
        {
            state.reference_selection = state
                .reference_selection
                .min(suggestions.len().saturating_sub(1));
            render_menu(
                frame,
                menu_area,
                suggestions,
                state.reference_selection,
                false,
            );
        } else if let Some(suggestions) = slash_suggestions {
            state.slash_selection = state
                .slash_selection
                .min(suggestions.len().saturating_sub(1));
            render_menu(frame, menu_area, &suggestions, state.slash_selection, false);
        }
    }
    if !header_area.is_empty() {
        frame.render_widget(
            Paragraph::new(composer_header_line(state, header_area.width)),
            header_area,
        );
    }
    let show_composer_cursor = !editor_focused && !modal_open && !state.tasks_centre.open;
    if let Some(block) = block {
        let body = block.inner(composer_area);
        frame.render_widget(block, composer_area);
        layout::render_wrapped_input(
            frame,
            body,
            &input_text,
            &wrapped_input,
            theme.style(Role::Text),
            show_composer_cursor,
        );
    } else if !composer_area.is_empty() {
        layout::render_wrapped_input(
            frame,
            composer_area,
            &input_text,
            &wrapped_input,
            theme.style(Role::Text),
            show_composer_cursor,
        );
    }
    if !footer_area.is_empty() {
        render_footer(frame, state, footer_area);
    }
    if let Some(picker) = state.picker.as_mut() {
        picker.selected = picker.selected.min(picker.match_count().saturating_sub(1));
        render_picker_popup(frame, picker);
    }
    let overlay_host = if transcript_area.is_empty() {
        chat_area
    } else {
        transcript_area
    };
    render_overlay(frame, state, overlay_host);
}

fn composer_block(state: &TuiState, budget: Rect) -> Block<'static> {
    let border_role = if state.editor_focused() {
        Role::Border
    } else {
        Role::Neutral
    };
    let block = Block::bordered()
        .border_set(DOTTED_BORDER)
        .border_style(current().style(border_role))
        .title(composer_title(state, budget.width));
    let inner = block.inner(budget);
    // Keep horizontal padding when three cells remain for editing; vertical air comes from
    // the shifted top/bottom braille border dots so a single-line draft stays compact.
    let horizontal = if inner.width >= 3 + 2 * MESSAGE_INSET {
        MESSAGE_INSET
    } else {
        0
    };
    block.padding(Padding::horizontal(horizontal))
}

fn render_transcript(
    frame: &mut Frame<'_>,
    state: &mut TuiState,
    area: Rect,
    committed_serial: u64,
) {
    let has_uncommitted = state
        .transcript
        .iter()
        .any(|entry| entry.serial > committed_serial);
    let mut tail = Vec::new();
    append_live_decorations(&mut tail, state, has_uncommitted);
    if committed_serial == 0 && state.transcript.is_empty() && tail.is_empty() {
        tail = welcome_lines(state, area.width, area.height);
    }
    state.reader.render_since(
        frame,
        area,
        &mut state.transcript_viewport,
        super::reader::TranscriptPass {
            entries: &state.transcript,
            tail,
            animated: motion::enabled(),
            min_serial: committed_serial,
        },
    );
}

fn resolve_chat_area(
    frame: &mut Frame<'_>,
    state: &mut TuiState,
    total_area: Rect,
    modal_open: bool,
) -> Option<Rect> {
    if state.tasks_centre.open {
        if let Some(editor) = state.editor.as_mut() {
            editor.area = Rect::default();
        }
        if total_area.width >= SIDEBAR_MIN_SPLIT_WIDTH {
            let sidebar_width = (total_area.width / 3).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
            let [sidebar_area, divider_area, right_area] = Layout::horizontal([
                Constraint::Length(sidebar_width),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .areas(total_area);
            super::tasks_centre::render(frame, sidebar_area, &mut state.tasks_centre);
            render_vertical_rule(frame, divider_area);
            return Some(right_area);
        }
        super::tasks_centre::render(frame, total_area, &mut state.tasks_centre);
        return None;
    }
    if let Some(editor) = state.editor.as_mut() {
        if total_area.width >= super::editor_pane::EDITOR_MIN_SPLIT_WIDTH {
            let theme = current();
            let left_width = total_area.width.saturating_sub(1) / 2;
            let [left_area, divider_area, editor_area] = Layout::horizontal([
                Constraint::Length(left_width),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .areas(total_area);
            let divider_style = theme.border(editor.focused && !modal_open);
            let divider_lines: Vec<Line<'static>> = (0..divider_area.height)
                .map(|_| Line::styled(RULE_V, divider_style))
                .collect();
            frame.render_widget(Paragraph::new(divider_lines), divider_area);
            editor.render(frame, editor_area, editor.focused && !modal_open);
            return Some(left_area);
        }
        if editor.focused && !modal_open {
            editor.render(frame, total_area, true);
            return None;
        }
        editor.area = Rect::default();
    }
    Some(total_area)
}

fn append_live_decorations(lines: &mut Vec<Line<'static>>, state: &TuiState, has_content: bool) {
    let mut has_content = has_content;
    for (capability, item) in state.visible_transcript_tails(std::time::Instant::now()) {
        if has_content {
            lines.push(Line::default());
        }
        let heading = item.symbol.as_ref().map_or_else(
            || sentence_case(capability),
            |symbol| sentence_case(symbol.as_str()),
        );
        lines.push(Line::from(vec![
            Span::styled("┊ ", current().style(Role::Muted)),
            Span::styled(heading, current().style(Role::Muted)),
        ]));
        let style = current().style(tone_role(item.tone));
        lines.extend(item.text.split('\n').map(|line| {
            Line::from(vec![
                Span::styled("┊ ", current().style(Role::Muted)),
                Span::styled(line.to_owned(), style),
            ])
        }));
        has_content = true;
    }
    if state
        .widgets
        .iter()
        .any(|(_, item)| item.slot == FrontendSlot::TranscriptTail && item.action.is_some())
    {
        lines.push(Line::styled(
            "┊ /queued to edit queued messages",
            current().style(Role::Muted),
        ));
    }
}

fn render_transcript_window<'a>(
    transcript: &'a mut VecDeque<TranscriptEntry>,
    width: u16,
    viewport: &mut super::Viewport,
    height: u16,
    tail: Vec<Line<'a>>,
    entry_height: usize,
) -> (Vec<Line<'a>>, u16) {
    let tail_heights = tail
        .iter()
        .map(|line| wrapped_line_height(line, width))
        .collect::<Vec<_>>();
    let content_height = entry_height.saturating_add(tail_heights.iter().sum());
    viewport.update(content_height, usize::from(height));

    let scroll = viewport.effective_scroll();
    let mut window = Window {
        scroll,
        end: scroll.saturating_add(viewport.page_height()),
        cursor: 0,
        first_skip: None,
        lines: Vec::new(),
    };
    for (separator, rendered) in rendered_entries(transcript, width) {
        if window.cursor >= window.end {
            break;
        }
        match separator {
            Separator::None => {}
            Separator::Blank => window.push(1, Line::default),
            Separator::Rule => window.push(1, || separator_line(width)),
        }
        // An entry wholly above the viewport only advances the cursor.
        if window.cursor.saturating_add(rendered.height) <= window.scroll {
            window.cursor = window.cursor.saturating_add(rendered.height);
            continue;
        }
        for (index, (line, height)) in rendered
            .lines
            .iter()
            .zip(&rendered.wrapped_heights)
            .enumerate()
        {
            if index == 0 && rendered.spinner {
                window.push(*height, || spinning_marker(line));
            } else {
                window.push(*height, || borrow_line(line));
            }
        }
    }
    for (line, line_height) in tail.into_iter().zip(tail_heights) {
        window.push(line_height, || line);
    }

    (
        window.lines,
        u16::try_from(window.first_skip.unwrap_or_default()).unwrap_or(u16::MAX),
    )
}

/// The rows `scroll..end` of a transcript, collected one wrapped line at a time.
struct Window<'a> {
    scroll: usize,
    end: usize,
    cursor: usize,
    /// Rows of the first visible line that sit above the viewport.
    first_skip: Option<usize>,
    lines: Vec<Line<'a>>,
}

impl<'a> Window<'a> {
    /// Advances past a line `height` rows tall, building it only when it is visible.
    fn push(&mut self, height: usize, line: impl FnOnce() -> Line<'a>) {
        let start = self.cursor;
        self.cursor = self.cursor.saturating_add(height);
        if height == 0 || start >= self.end || self.cursor <= self.scroll {
            return;
        }
        if self.first_skip.is_none() {
            self.first_skip = Some(self.scroll.saturating_sub(start));
        }
        self.lines.push(line());
    }
}

/// What precedes a transcript entry: nothing inside a group, a rule before a user message,
/// and a blank line otherwise. Either fills exactly one row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Separator {
    None,
    Blank,
    Rule,
}

/// Each entry's separator and rendered lines, rendering entries whose cache is stale.
fn rendered_entries(
    transcript: &mut VecDeque<TranscriptEntry>,
    width: u16,
) -> impl Iterator<Item = (Separator, &RenderedTranscript)> {
    let mut previous_group: Option<Option<&super::BlockKey>> = None;
    transcript.iter_mut().filter_map(move |entry| {
        ensure_rendered(entry, width);
        let entry = &*entry;
        let separator = match previous_group {
            None => Separator::None,
            Some(previous) if entry.group.is_some() && entry.group.as_ref() == previous => {
                Separator::None
            }
            Some(_) if matches!(entry.tone, TranscriptTone::User) => Separator::Rule,
            Some(_) => Separator::Blank,
        };
        previous_group = Some(entry.group.as_ref());
        entry
            .rendered
            .as_ref()
            .map(|(_, rendered)| (separator, rendered))
    })
}

/// The rows the transcript fills at `width`, and whether it has any line at all.
fn transcript_height(transcript: &mut VecDeque<TranscriptEntry>, width: u16) -> (usize, bool) {
    let mut height = 0_usize;
    let mut has_lines = false;
    for (separator, rendered) in rendered_entries(transcript, width) {
        if separator != Separator::None {
            height = height.saturating_add(1);
            has_lines = true;
        }
        height = height.saturating_add(rendered.height);
        has_lines |= !rendered.lines.is_empty();
    }
    (height, has_lines)
}

fn ensure_rendered(entry: &mut TranscriptEntry, width: u16) {
    if entry
        .rendered
        .as_ref()
        .is_some_and(|(cached_width, rendered)| {
            *cached_width == width && rendered.source_bytes == entry.text.len()
        })
    {
        return;
    }
    if entry.role.is_none()
        && is_markdown(entry.tone)
        && entry.format != FrontendBlockFormat::UnifiedDiff
        && let Some(cache) = entry.stream.as_deref_mut()
    {
        let (first, role) = snapshot_mark(entry.tone);
        let prefix = markdown::LinePrefix {
            first,
            rest: "  ",
            style: current().style(role),
        };
        let (cached_width, rendered) = entry.rendered.get_or_insert_with(|| {
            (
                width,
                RenderedTranscript {
                    lines: Vec::new(),
                    wrapped_heights: Vec::new(),
                    height: 0,
                    source_bytes: 0,
                    spinner: false,
                },
            )
        });
        if *cached_width != width {
            *cached_width = width;
            rendered.lines.clear();
            rendered.wrapped_heights.clear();
            rendered.height = 0;
        }
        let keep = cache.render_into(
            &entry.text,
            tone_style(entry.tone),
            markdown_width(width),
            Some(prefix),
            &mut rendered.lines,
        );
        let kept = keep.min(rendered.wrapped_heights.len());
        let removed_height: usize = rendered.wrapped_heights.drain(kept..).sum();
        rendered.height = rendered.height.saturating_sub(removed_height);
        for line in rendered.lines.get(kept..).unwrap_or_default() {
            let line_height = wrapped_line_height(line, width);
            rendered.wrapped_heights.push(line_height);
            rendered.height = rendered.height.saturating_add(line_height);
        }
        rendered.source_bytes = entry.text.len();
        return;
    }
    let text = &entry.text;
    let mut lines = Vec::new();
    if entry.role.is_some() {
        push_block_lines(&mut lines, entry, width);
    } else {
        push_lines(&mut lines, text, entry.tone, entry.format, width);
    }
    let heights: Vec<usize> = lines
        .iter()
        .map(|line| wrapped_line_height(line, width))
        .collect();
    let spinner = entry.pending
        && entry.role == Some(FrontendBlockRole::Tool)
        && entry
            .title
            .as_deref()
            .is_some_and(|title| !title.is_empty());
    entry.rendered = Some((
        width,
        RenderedTranscript {
            lines,
            height: heights.iter().sum(),
            wrapped_heights: heights,
            source_bytes: entry.text.len(),
            spinner,
        },
    ));
}

/// A running tool's label stays readable; only its adjacent activity mark animates.
fn spinning_marker<'a>(line: &'a Line<'_>) -> Line<'a> {
    let mut line = borrow_line(line);
    if let Some(marker) = line.spans.first_mut() {
        marker.content = motion::spinner_marker().into();
    }
    line
}

fn wrapped_line_height(line: &Line<'_>, width: u16) -> usize {
    if width == 0 || line.width() <= usize::from(width) {
        return 1;
    }
    Paragraph::new(borrow_line(line))
        .wrap(Wrap { trim: false })
        .line_count(width)
}

/// The rule before a user message: dotted, densest in the middle, fading out at both ends.
fn separator_line(width: u16) -> Line<'static> {
    Line::styled(dither::fading_rule(width), current().style(Role::Neutral))
}

pub(super) fn render_overlay(frame: &mut Frame<'_>, state: &mut TuiState, chat: Rect) {
    let Some(preview) = state.preview.as_mut() else {
        if let Some(overlay) = state.capability_overlay.as_mut() {
            render_capability_overlay(frame, overlay);
        }
        return;
    };
    let snapshot = match &mut preview.content {
        PreviewContent::BackgroundCommands => {
            background_commands::render(
                frame,
                chat,
                preview,
                background_jobs(&state.widgets).items,
                state.disconnected,
            );
            return;
        }
        PreviewContent::Help(commands) => {
            render_help_overlay(frame, &preview.title, commands, &mut preview.viewport);
            return;
        }
        PreviewContent::Diff(browser) => {
            browser.render(frame, frame.area(), &preview.title);
            return;
        }
        PreviewContent::Snapshot(snapshot) => snapshot,
    };
    let theme = current();
    let area = popup::centered_area(
        frame.area(),
        PREVIEW_POPUP_WIDTH_PCT,
        PREVIEW_POPUP_HEIGHT_PCT,
    );
    if area.width < 3 || area.height < 3 {
        return;
    }
    let mut title_spans = vec![Span::styled(
        format!(" {}", preview.title),
        theme.style(Role::Accent).add_modifier(Modifier::BOLD),
    )];
    if snapshot.next.is_some() {
        title_spans.push(Span::styled(
            " · O older",
            theme.style(Role::AccentStrong).add_modifier(Modifier::BOLD),
        ));
    }
    if !preview.subtitle.is_empty() {
        title_spans.push(Span::styled(
            format!(" · {}", preview.subtitle),
            theme.style(Role::Info).add_modifier(Modifier::BOLD),
        ));
    }
    title_spans.push(Span::styled(
        " · ↑↓/PgUp/PgDn scroll · drag to copy · Esc close ",
        theme.style(Role::Muted),
    ));
    let block = Block::bordered()
        .style(theme.style(Role::Canvas))
        .border_style(theme.border(true))
        .title(Line::from(title_spans));
    let inner = popup::render(frame, area, block);
    let (lines, scroll) =
        snapshot_preview_window(&mut snapshot.transcript, &mut preview.viewport, inner);
    let paragraph = Paragraph::new(Text::from(lines))
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));

    frame.render_widget(paragraph, inner);
}

fn render_help_overlay(
    frame: &mut Frame<'_>,
    title: &str,
    commands: &[MenuItem],
    viewport: &mut super::Viewport,
) {
    let area = popup::centered_area(frame.area(), POPUP_WIDTH_PCT, PREVIEW_POPUP_HEIGHT_PCT);
    if area.width < 3 || area.height < 5 {
        return;
    }
    let theme = current();
    let block = Block::bordered()
        .style(theme.style(Role::Canvas))
        .border_style(theme.border(true));
    let inner = popup::render(frame, area, block);
    let padded = Rect::new(
        inner.x.saturating_add(1),
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    );
    if padded.width == 0 || padded.height < 4 {
        return;
    }
    let [
        title_area,
        top_rule_area,
        body_area,
        bottom_rule_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(padded);

    frame.render_widget(Paragraph::new(page_title(title)), title_area);
    frame.render_widget(
        Paragraph::new(rule_line(top_rule_area.width)),
        top_rule_area,
    );

    let lines = help_overlay_lines(commands, usize::from(body_area.width));
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_lines = paragraph.line_count(body_area.width.max(1));
    viewport.update(total_lines, usize::from(body_area.height));
    let effective_scroll = viewport.effective_scroll();
    let scroll = u16::try_from(effective_scroll).unwrap_or(u16::MAX);
    frame.render_widget(paragraph.scroll((scroll, 0)), body_area);

    let max_scroll = viewport.max_scroll();
    let bottom_rule = if max_scroll > 0 {
        let notice = (effective_scroll < max_scroll).then_some(("↓ more", Role::Info));
        rule_with_counter(
            bottom_rule_area.width,
            notice,
            effective_scroll,
            max_scroll + 1,
        )
    } else {
        rule_line(bottom_rule_area.width)
    };
    frame.render_widget(Paragraph::new(bottom_rule), bottom_rule_area);
    frame.render_widget(
        Paragraph::new(key_legend(&[
            ("esc", "close"),
            ("q", "close"),
            ("↑/↓", "scroll"),
            ("PgUp/PgDn", "page"),
        ])),
        footer_area,
    );
}

fn help_overlay_lines(commands: &[MenuItem], width: usize) -> Vec<Line<'static>> {
    let theme = current();
    let key_width = UiCatalog::KEY_HINTS
        .iter()
        .chain(UiCatalog::EDIT_HINTS)
        .map(|(key, _)| key.chars().count())
        .max()
        .unwrap_or(16)
        + 2;
    let mut lines = Vec::new();
    lines.push(Line::styled("Keyboard", theme.subheading()));
    for &(key, label) in UiCatalog::KEY_HINTS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<key_width$}"), theme.key_hint()),
            Span::styled(label, theme.style(Role::Muted)),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled("Editing", theme.subheading()));
    for &(key, label) in UiCatalog::EDIT_HINTS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<key_width$}"), theme.key_hint()),
            Span::styled(label, theme.style(Role::Muted)),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled("Commands", theme.subheading()));
    let cmd_width = commands
        .iter()
        .map(|item| item.label.chars().count())
        .max()
        .unwrap_or(16)
        .min(width / 2)
        + 2;
    for (index, item) in commands.iter().enumerate() {
        let stripe = index % 2 == 1;
        let label_style = if stripe {
            theme
                .row_stripe()
                .patch(theme.style(Role::Accent).add_modifier(Modifier::BOLD))
        } else {
            theme.style(Role::Accent).add_modifier(Modifier::BOLD)
        };
        let desc_style = if stripe {
            theme.row_stripe().patch(theme.style(Role::Muted))
        } else {
            theme.style(Role::Muted)
        };
        let mut spans = vec![
            Span::styled(
                format!("  {:<cmd_width$}", terminal_text(&item.label)),
                label_style,
            ),
            Span::styled(terminal_text(&item.description), desc_style),
        ];
        if stripe {
            pad_line(&mut spans, width, theme.row_stripe());
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn snapshot_preview_window<'a>(
    transcript: &'a mut VecDeque<TranscriptEntry>,
    viewport: &mut super::Viewport,
    area: Rect,
) -> (Vec<Line<'a>>, u16) {
    let (content_height, has_transcript) = transcript_height(transcript, area.width);
    let mut tail = Vec::new();
    if !has_transcript {
        tail.push(Line::styled(
            "No transcript events.",
            current().style(Role::Muted),
        ));
    }
    render_transcript_window(
        transcript,
        area.width,
        viewport,
        area.height,
        tail,
        content_height,
    )
}

#[cfg(test)]
pub(super) fn transcript_lines<'a>(
    entries: impl Iterator<Item = &'a mut TranscriptEntry>,
    width: u16,
) -> Vec<Line<'static>> {
    let mut previous_group = None;
    let mut has_previous = false;
    let mut lines = Vec::new();
    for entry in entries {
        let grouped = entry.group.is_some() && entry.group == previous_group;
        if has_previous && !grouped {
            if matches!(entry.tone, TranscriptTone::User) {
                lines.push(separator_line(width));
            } else {
                lines.push(Line::default());
            }
        }
        ensure_rendered(entry, width);
        if let Some((_, rendered)) = &entry.rendered {
            lines.extend(rendered.lines.iter().cloned());
        }
        previous_group.clone_from(&entry.group);
        has_previous = true;
    }
    lines
}

fn push_block_lines(lines: &mut Vec<Line<'static>>, entry: &TranscriptEntry, width: u16) {
    if entry.format == FrontendBlockFormat::UnifiedDiff
        && push_unified_diff(lines, &entry.text, usize::from(width))
    {
        return;
    }
    let Some(title) = entry.title.as_deref().filter(|title| !title.is_empty()) else {
        push_lines(lines, &entry.text, entry.tone, entry.format, width);
        return;
    };
    let theme = current();
    let marker_role = if entry.pending {
        Role::Accent
    } else {
        transcript_role(entry.tone)
    };
    let marker = if entry.pending {
        AGENT_MARKER
    } else if matches!(entry.tone, TranscriptTone::Error) {
        FAILED_MARKER
    } else {
        DONE_MARKER
    };
    let detail = entry.detail.as_deref();
    let compact = detail
        .filter(|_| entry.pending && entry.role == Some(FrontendBlockRole::Tool))
        .map(super::compact_tool_detail);
    let detail = compact.as_deref().or(detail);
    let inline_detail = detail.is_some_and(|detail| {
        !detail.contains('\n')
            && Line::from(format!("{AGENT_MARKER}{title} {detail}")).width() <= usize::from(width)
    });
    let mut header = vec![
        Span::styled(
            marker,
            theme.style(marker_role).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            title.to_owned(),
            theme.style(Role::Text).add_modifier(Modifier::BOLD),
        ),
    ];
    if inline_detail {
        header.push(Span::raw(" "));
        header.push(Span::styled(
            detail.unwrap_or_default().to_owned(),
            theme.style(Role::Code),
        ));
    }
    lines.push(Line::from(header));

    let mut first = true;
    if let Some(detail) = detail.filter(|_| !inline_detail) {
        for line in detail.split('\n') {
            push_tree_line(lines, &mut first, line, theme.style(Role::Code));
        }
    }
    let output_style = theme
        .style(if matches!(entry.tone, TranscriptTone::Error) {
            Role::Error
        } else {
            Role::Text
        })
        .add_modifier(Modifier::DIM);
    if !entry.text.is_empty() {
        for line in entry.text.split('\n') {
            push_tree_line(lines, &mut first, line, output_style);
        }
    }
}

fn push_tree_line(lines: &mut Vec<Line<'static>>, first: &mut bool, text: &str, style: Style) {
    lines.push(Line::from(vec![
        Span::styled(if *first { "  └ " } else { "    " }, style),
        Span::styled(text.to_owned(), style),
    ]));
    *first = false;
}

fn push_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    tone: TranscriptTone,
    format: FrontendBlockFormat,
    width: u16,
) {
    if format == FrontendBlockFormat::UnifiedDiff
        && push_unified_diff(lines, text, usize::from(width))
    {
        return;
    }
    if is_markdown(tone) {
        push_markdown(
            lines,
            markdown::render(text, tone_style(tone), markdown_width(width)),
            tone,
        );
        return;
    }
    let theme = current();
    let style = tone_style(tone);
    if tone == TranscriptTone::BackgroundCommand {
        lines.push(Line::styled(
            BACKGROUND_COMMAND_LABEL,
            style.add_modifier(Modifier::BOLD),
        ));
        lines.extend(
            text.split('\n')
                .map(|line| Line::styled(line.to_owned(), style)),
        );
        return;
    }
    if matches!(tone, TranscriptTone::User) {
        lines.extend(text.split('\n').map(|line| {
            line.strip_prefix(USER_PREFIX).map_or_else(
                || Line::styled(line.to_owned(), style),
                |content| {
                    Line::from(vec![
                        Span::styled(
                            USER_BAR,
                            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(content.to_owned(), style.add_modifier(Modifier::BOLD)),
                    ])
                },
            )
        }));
        return;
    }
    lines.extend(text.split('\n').map(|line| {
        line.strip_prefix(AGENT_MARKER).map_or_else(
            || Line::styled(line.to_owned(), style),
            |content| {
                Line::from(vec![
                    Span::styled(AGENT_MARKER, theme.style(Role::Accent)),
                    Span::styled(content.to_owned(), style),
                ])
            },
        )
    }));
}

/// Whether entries of `tone` are rendered as Markdown behind the agent marker.
const fn is_markdown(tone: TranscriptTone) -> bool {
    matches!(tone, TranscriptTone::Assistant | TranscriptTone::Reasoning)
}

fn tone_style(tone: TranscriptTone) -> Style {
    current().style(transcript_role(tone))
}

/// Markdown wraps two columns narrower to leave room for the agent marker.
fn markdown_width(width: u16) -> usize {
    usize::from(width.saturating_sub(2))
}

const fn snapshot_mark(tone: TranscriptTone) -> (&'static str, Role) {
    if matches!(tone, TranscriptTone::Reasoning) {
        (motion::HALF_MOON, Role::ThinkingSand)
    } else {
        (AGENT_MARKER, Role::Accent)
    }
}

fn push_markdown(
    lines: &mut Vec<Line<'static>>,
    rendered: impl IntoIterator<Item = Line<'static>>,
    tone: TranscriptTone,
) {
    let (first, role) = snapshot_mark(tone);
    let marker = current().style(role);
    for (index, mut line) in rendered.into_iter().enumerate() {
        line.spans.insert(
            0,
            Span::styled(if index == 0 { first } else { "  " }, marker),
        );
        lines.push(line);
    }
}

pub(super) fn push_unified_diff(lines: &mut Vec<Line<'static>>, text: &str, width: usize) -> bool {
    if !text.starts_with("diff --git ") && !text.contains("\ndiff --git ") {
        return push_diff_patch(lines, text, width);
    }
    for section in unified_diff_files(text) {
        if !push_diff_patch(lines, section, width) {
            lines.extend(
                section
                    .lines()
                    .map(|line| Line::styled(line.to_owned(), current().style(Role::Text))),
            );
        }
    }
    true
}

pub(super) fn push_diff_patch(lines: &mut Vec<Line<'static>>, text: &str, width: usize) -> bool {
    let Ok(patch) = Patch::from_str(text) else {
        return false;
    };
    if patch.hunks().is_empty() {
        return false;
    }
    let theme = current();
    // diffy discards Git's mode, rename, and other preamble metadata.
    lines.extend(
        text.lines()
            .take_while(|line| {
                !line.starts_with("--- ") && !line.starts_with("+++ ") && !line.starts_with("@@ ")
            })
            .map(|line| Line::styled(line.to_owned(), theme.style(Role::Muted))),
    );
    let raw_path = patch
        .modified()
        .filter(|path| *path != "/dev/null")
        .or_else(|| patch.original())
        .unwrap_or("file");
    let display_path = crate::frontend::terminal::terminal_line(raw_path);
    let (added, removed, max_line_number) =
        patch
            .hunks()
            .iter()
            .fold((0, 0, 0), |(added, removed, max), hunk| {
                let mut old_line = hunk.old_range().start();
                let mut new_line = hunk.new_range().start();
                let mut added = added;
                let mut removed = removed;
                let mut max = max;
                for line in hunk.lines() {
                    match line {
                        DiffLine::Insert(_) => {
                            added += 1;
                            max = max.max(new_line);
                            new_line += 1;
                        }
                        DiffLine::Delete(_) => {
                            removed += 1;
                            max = max.max(old_line);
                            old_line += 1;
                        }
                        DiffLine::Context(_) => {
                            max = max.max(old_line).max(new_line);
                            old_line += 1;
                            new_line += 1;
                        }
                    }
                }
                (added, removed, max)
            });
    lines.push(Line::from(vec![
        Span::styled(DONE_MARKER, theme.style(Role::Success)),
        Span::styled(
            "Edited ",
            theme.style(Role::Text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(display_path, theme.style(Role::Code)),
        Span::raw(" ("),
        Span::styled(format!("+{added}"), theme.style(Role::Success)),
        Span::raw(" "),
        Span::styled(format!("-{removed}"), theme.style(Role::Error)),
        Span::raw(")"),
    ]));

    let number_width = max_line_number.max(1).to_string().len();
    for hunk in patch.hunks() {
        lines.push(Line::styled(
            format!(
                "@@ -{} +{} @@{}",
                hunk.old_range(),
                hunk.new_range(),
                hunk.function_context().unwrap_or("")
            ),
            theme.style(Role::Info),
        ));
        let mut old_line = hunk.old_range().start();
        let mut new_line = hunk.new_range().start();
        let hunk_text = hunk
            .lines()
            .iter()
            .map(|line| match line {
                DiffLine::Insert(content)
                | DiffLine::Delete(content)
                | DiffLine::Context(content) => *content,
            })
            .collect::<String>();
        let mut syntax = highlight::lines(&hunk_text, raw_path)
            .filter(|syntax| syntax.len() == hunk.lines().len());
        for (index, line) in hunk.lines().iter().enumerate() {
            let (old_number, new_number, sign, sign_role, content) = match line {
                DiffLine::Insert(content) => {
                    let number = new_line;
                    new_line += 1;
                    (
                        String::new(),
                        number.to_string(),
                        "+",
                        Role::Success,
                        content,
                    )
                }
                DiffLine::Delete(content) => {
                    let number = old_line;
                    old_line += 1;
                    (number.to_string(), String::new(), "-", Role::Error, content)
                }
                DiffLine::Context(content) => {
                    let numbers = (old_line.to_string(), new_line.to_string());
                    old_line += 1;
                    new_line += 1;
                    (numbers.0, numbers.1, " ", Role::Text, content)
                }
            };
            let mut spans = vec![
                Span::styled(
                    format!(" {old_number:>number_width$} {new_number:>number_width$} "),
                    theme.style(Role::Muted),
                ),
                Span::styled(sign, theme.style(sign_role)),
            ];
            if let Some(syntax) = syntax
                .as_mut()
                .and_then(|syntax_lines| syntax_lines.get_mut(index))
            {
                spans.append(syntax);
            } else {
                spans.push(Span::styled(
                    content.trim_end_matches(['\n', '\r']).to_owned(),
                    theme.style(Role::Text),
                ));
            }
            let mut line = Line::from(spans);
            let padding = width.saturating_sub(line.width());
            if padding > 0 {
                line.push_span(Span::raw(" ".repeat(padding)));
            }
            lines.push(line);
            if !content.ends_with('\n') {
                lines.push(Line::styled(
                    "      \\ No newline at end of file",
                    theme.style(Role::Muted),
                ));
            }
        }
    }
    true
}

const fn transcript_role(tone: TranscriptTone) -> Role {
    match tone {
        TranscriptTone::Assistant | TranscriptTone::User => Role::Text,
        TranscriptTone::Reasoning => Role::Reasoning,
        TranscriptTone::BackgroundCommand => Role::BackgroundCommand,
        TranscriptTone::Neutral => Role::Neutral,
        TranscriptTone::Success => Role::Success,
        TranscriptTone::Warning => Role::Warning,
        TranscriptTone::Error => Role::Error,
    }
}

/// The chat header shown before the first message: the animated 16×16 thinkingsand moon
/// cycling its phases beside the Bot summary, over a gently shimmering dotted rule.
/// Adapts to both width and height, and truncates long values so lines never wrap and clip
/// the top of the header off-screen.
fn welcome_lines(state: &TuiState, width: u16, height: u16) -> Vec<Line<'static>> {
    if height == 0 || width == 0 {
        return Vec::new();
    }
    let theme = current();
    let max_cols = usize::from(width);
    let mut summary = state.agent_summary.lines().map(terminal_text);
    let heading = summary.next().unwrap_or_default();
    let heading = heading
        .strip_prefix("MÖBIUS ")
        .unwrap_or(&heading)
        .to_owned();
    let details = summary.next().unwrap_or_default();
    let workspace_line = summary
        .find(|line| line.starts_with("workspace: "))
        .unwrap_or_else(|| format!("workspace: {}", state.cwd));
    let max_rows = usize::from(height);
    let name = Span::styled(
        "möbius",
        theme.style(Role::Text).add_modifier(Modifier::BOLD),
    );
    let full_width_fits = max_cols >= motion::MOON_LOGO_COLS + WELCOME_MIN_TEXT_WIDTH;
    if !full_width_fits || max_rows < motion::MOON_LOGO_ROWS {
        let logo_prefix = format!("{LOGO_LINE} ");
        let prefix_cols = Span::raw(logo_prefix.as_str()).width() + name.width();
        let mut line0 = vec![
            Span::styled(logo_prefix, theme.style(Role::ThinkingSand)),
            name,
        ];
        if !heading.is_empty() && max_cols > prefix_cols + 1 {
            let room = max_cols.saturating_sub(prefix_cols + 1);
            line0.push(Span::styled(
                format!(" {}", truncate_width(&heading, room)),
                theme.style(Role::Muted),
            ));
        }
        let mut compact = vec![Line::from(line0)];
        let hint = truncate_width("Esc tasks centre · /resume chats · /help", max_cols);
        if compact.len() < max_rows {
            compact.push(Line::styled(hint, theme.style(Role::Muted)));
        }
        if compact.len() < max_rows {
            let detail_line = if let Some(path) = workspace_line.strip_prefix("workspace: ") {
                let short = crate::frontend::terminal::shorten_home(path);
                let label = "workspace: ";
                let room = max_cols.saturating_sub(label.len());
                Line::from(vec![
                    Span::styled(label, theme.style(Role::Muted)),
                    Span::styled(truncate_width(&short, room), theme.style(Role::Neutral)),
                ])
            } else {
                Line::styled(truncate_width(&details, max_cols), theme.style(Role::Muted))
            };
            compact.insert(1, detail_line);
        }
        return compact;
    }
    let moon = motion::moon_logo(motion::enabled());
    let moon_style = theme.style(Role::ThinkingSand);
    let text_cols = max_cols.saturating_sub(motion::MOON_LOGO_COLS + 4);
    let row_prefix = |cell: String| {
        vec![
            Span::raw(" "),
            Span::styled(cell, moon_style),
            Span::raw("   "),
        ]
    };
    let [r0, r1, r2, r3] = moon;
    let mut line0 = row_prefix(r0);
    let name_cols = name.width();
    line0.push(name);
    if !heading.is_empty() && text_cols > name_cols + 2 {
        line0.push(Span::styled(
            format!(
                "  {}",
                truncate_width(&heading, text_cols.saturating_sub(name_cols + 2))
            ),
            theme.style(Role::Info),
        ));
    }
    let mut line1 = row_prefix(r1);
    if let Some(model) = details.strip_prefix("model: ") {
        let label = "model: ";
        line1.push(Span::styled(label, theme.style(Role::Muted)));
        line1.push(Span::styled(
            truncate_width(model, text_cols.saturating_sub(label.len())),
            theme.style(Role::Reasoning),
        ));
    } else {
        line1.push(Span::styled(
            truncate_width(&details, text_cols),
            theme.style(Role::Muted),
        ));
    }
    let mut line2 = row_prefix(r2);
    if let Some(path) = workspace_line.strip_prefix("workspace: ") {
        let label = "workspace: ";
        let short = crate::frontend::terminal::shorten_home(path);
        line2.push(Span::styled(label, theme.style(Role::Muted)));
        line2.push(Span::styled(
            truncate_width(&short, text_cols.saturating_sub(label.len())),
            theme.style(Role::Neutral),
        ));
    } else {
        line2.push(Span::styled(
            truncate_width(&workspace_line, text_cols),
            theme.style(Role::Muted),
        ));
    }
    let mut line3 = row_prefix(r3);
    line3.push(Span::styled(
        truncate_width("Esc tasks centre · /resume chats · /help", text_cols),
        theme.style(Role::Muted),
    ));
    let mut full = vec![
        Line::from(line0),
        Line::from(line1),
        Line::from(line2),
        Line::from(line3),
    ];
    let rule = dither::shimmer_trailing_rule(width.min(WELCOME_RULE_WIDTH), motion::elapsed());
    if full.len() + 2 <= max_rows {
        full.push(Line::default());
        full.push(Line::styled(rule, theme.style(Role::Neutral)));
    } else if full.len() < max_rows {
        full.push(Line::styled(rule, theme.style(Role::Neutral)));
    }
    full
}

const fn tone_role(tone: FrontendTone) -> Role {
    match tone {
        FrontendTone::Neutral => Role::Neutral,
        FrontendTone::Success => Role::Success,
        FrontendTone::Warning => Role::Warning,
        FrontendTone::Error => Role::Error,
    }
}

fn composer_text(state: &TuiState) -> (String, usize) {
    let (input, cursor) = state.visible_input();
    let mut text = state
        .composer
        .attachments
        .iter()
        .map(attachment_label)
        .collect::<Vec<_>>()
        .join(" · ");
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(COMPOSER_PROMPT);
    let cursor_byte = text.len() + cursor;
    text.push_str(&input);
    (text, cursor_byte)
}

fn has_active_header(state: &TuiState) -> bool {
    state.approval().is_some()
        || state.input_limit_reached
        || state.background_approval_count > 0
        || state.disconnected
        || state.is_working()
        || state.question_answer.is_some()
        || !widget_line(&state.widgets, FrontendSlot::ComposerHeader)
            .spans
            .is_empty()
}

fn render_footer(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    frame.render_widget(
        Paragraph::new(footer_line(state, area.width)).alignment(Alignment::Right),
        area,
    );
}

fn footer_line(state: &TuiState, width: u16) -> Line<'_> {
    let theme = current();
    let reasoning = state.model.reasoning_effort.as_deref().unwrap_or("—");
    let context = state
        .usage
        .context_fill
        .map_or_else(|| "—".into(), |value| format!("{value:.1}%"));
    let cache = state
        .usage
        .cache_hit
        .map_or_else(|| "—".into(), |value| format!("{value:.1}%"));
    let folder = state
        .cwd
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(&state.cwd);
    let mut values = vec![
        (format!("cache {cache}"), Role::Neutral),
        (format!("context {context}"), Role::Code),
        (
            format!(
                "{} {}",
                display_value(&state.model.model),
                display_value(reasoning)
            ),
            Role::Reasoning,
        ),
        (display_value(folder), Role::Info),
    ];
    for (label, summary) in ["staged", "unstaged"].into_iter().zip(&state.git_diff) {
        if let Some(summary) = summary {
            values.push((format!("{label} {summary}"), Role::Success));
        }
    }
    let attention = state.approvals.len()
        + state
            .widgets
            .iter()
            .flat_map(|(_, widget)| widget.pending_attention_items())
            .count();
    let mut widget_spans = widget_line(&state.widgets, FrontendSlot::Header).spans;
    if attention > 0 {
        separator(&mut widget_spans);
        widget_spans.push(Span::styled(
            format!("attention {attention} · /attention"),
            theme.style(Role::Warning),
        ));
    }
    let footer_widgets = widget_line(&state.widgets, FrontendSlot::ComposerFooter);
    if !footer_widgets.spans.is_empty() {
        separator(&mut widget_spans);
        widget_spans.extend(footer_widgets.spans);
    }
    let mut spans = widget_spans;
    let full_width = values.iter().enumerate().fold(
        spans.iter().map(Span::width).sum::<usize>(),
        |width, (index, (value, _))| {
            width
                + usize::from(!spans.is_empty() || index > 0) * 3
                + Span::raw(value.as_str()).width()
        },
    );
    if full_width <= usize::from(width) {
        for (value, role) in values {
            separator(&mut spans);
            spans.push(Span::styled(value, theme.style(role)));
        }
        return Line::from(spans);
    }

    let mut used = spans.iter().map(Span::width).sum::<usize>();
    for index in [2, 4, 5, 1, 3] {
        let Some((value, role)) = values.get_mut(index) else {
            continue;
        };
        let next = used + usize::from(!spans.is_empty()) * 3 + Span::raw(value.as_str()).width();
        if next <= usize::from(width) {
            separator(&mut spans);
            spans.push(Span::styled(std::mem::take(value), theme.style(*role)));
            used = next;
        }
    }
    if spans.is_empty() {
        let (value, role) = values.swap_remove(2);
        Line::styled(value, theme.style(role))
    } else {
        Line::from(spans)
    }
}

fn widget_line(widgets: &[(Arc<str>, Arc<FrontendWidget>)], slot: FrontendSlot) -> Line<'_> {
    let theme = current();
    let mut spans = Vec::new();
    for (_, item) in widgets.iter().filter(|(capability, item)| {
        item.slot == slot && item.shows_slot_indicator() && !is_background_jobs(capability, item)
    }) {
        separator(&mut spans);
        let style = if slot == FrontendSlot::ComposerHeader && item.tone == FrontendTone::Neutral {
            theme.style(Role::Muted)
        } else {
            theme.style(tone_role(item.tone))
        };
        spans.push(Span::styled(item.text.as_str(), style));
    }
    Line::from(spans)
}

fn composer_header_line(state: &TuiState, width: u16) -> Line<'_> {
    let mut line = status_line(state, width);
    let widgets = widget_line(&state.widgets, FrontendSlot::ComposerHeader);
    if line.width() > 0 && widgets.width() > 0 {
        line.push_span(Span::styled(" · ", current().style(Role::Muted)));
    }
    for span in widgets.spans {
        line.push_span(span);
    }
    line
}

fn separator(spans: &mut Vec<Span<'_>>) {
    if !spans.is_empty() {
        spans.push(Span::styled(" ⠶ ", current().style(Role::Border)));
    }
}

fn composer_title(state: &TuiState, width: u16) -> Line<'static> {
    let theme = current();
    let (status, role) = if state.approval().is_some() {
        ("approval", Role::Warning)
    } else if state.disconnected {
        ("disconnected", Role::Error)
    } else if state.is_working() {
        ("working", Role::Warm)
    } else {
        ("ready", Role::Accent)
    };
    let mut title = Line::styled(
        if width < 26 {
            format!(" {status} ")
        } else {
            format!(" möbius · {status} ")
        },
        theme.style(role),
    );
    let room = usize::from(width.saturating_sub(2)).saturating_sub(title.width());
    let open = state
        .preview
        .as_ref()
        .is_some_and(|preview| matches!(preview.content, PreviewContent::BackgroundCommands));
    let hint = background_commands::status_hint(
        &background_jobs(&state.widgets),
        room,
        open,
        state.disconnected,
    );
    title.push_span(Span::styled(hint, theme.style(Role::BackgroundCommand)));
    title
}

/// What the running turn is doing now: its newest running tool, else its reasoning headline.
fn activity_label(state: &TuiState) -> &str {
    state
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.pending && entry.role == Some(FrontendBlockRole::Tool))
        .and_then(|entry| entry.title.as_deref())
        .or(state.reasoning_title.as_deref())
        .and_then(|label| label.lines().next())
        .filter(|label| !label.trim().is_empty())
        .unwrap_or("Working")
}

/// The working turn's spinner, step and elapsed time, then its keys. The keys drop first and
/// the step label shrinks next, so the clock always fits.
fn activity_line(state: &TuiState, width: u16) -> Line<'static> {
    let theme = current();
    let elapsed = state.turn_started_at.map_or_default(|started| {
        format!(
            " · {}",
            crate::frontend::terminal::elapsed_label(started.elapsed())
        )
    });
    let keys = if state.composer_target_turn().is_some() {
        format!(
            " · Esc stop · Enter {} · Alt+Enter {}",
            delivery_label(state.message_delivery()),
            delivery_label(state.alternate_message_delivery())
        )
    } else {
        " · Esc stop".to_owned()
    };
    let sleeping = state
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.pending && entry.role == Some(FrontendBlockRole::Tool))
        .is_some_and(|entry| entry.symbol == Some(mobius::protocol::FrontendSymbol::Clock));
    let (loader, loader_role) = if sleeping {
        ("◷ ".into(), Role::Muted)
    } else if motion::enabled() {
        (
            format!("{} ", dither::sweep(LOADER_COLUMNS, motion::elapsed())),
            Role::Accent,
        )
    } else {
        ("◌ ".into(), Role::Accent)
    };
    let room = usize::from(width)
        .saturating_sub(Span::raw(loader.as_str()).width() + Span::raw(elapsed.as_str()).width());
    let keys = if Span::raw(keys.as_str()).width() + MIN_ACTIVITY_LABEL_WIDTH <= room {
        keys
    } else {
        String::new()
    };
    let room = room.saturating_sub(Span::raw(keys.as_str()).width()).max(1);
    let mut label = terminal_text(activity_label(state));
    if Span::raw(label.as_str()).width() > room {
        label = label.chars().take(room.saturating_sub(1)).collect();
        label.push('…');
    }
    let mut spans = vec![
        Span::styled(loader, theme.style(loader_role)),
        Span::styled(label, theme.style(Role::Text).add_modifier(Modifier::BOLD)),
    ];
    spans.push(Span::styled(elapsed, theme.style(Role::Text)));
    spans.push(Span::styled(keys, theme.style(Role::Muted)));
    Line::from(spans)
}

fn status_line(state: &TuiState, width: u16) -> Line<'static> {
    let theme = current();
    if state.approval().is_some() {
        return Line::styled(
            "approval needed · Esc stops the turn",
            theme.style(Role::Warning),
        );
    }
    if state.input_limit_reached {
        return Line::styled(
            "input limit reached · maximum 1 MiB",
            theme.style(Role::Warning),
        );
    }
    if state.background_approval_count > 0 {
        return Line::styled(
            format!(
                "{} background approval{} · /events",
                state.background_approval_count,
                if state.background_approval_count == 1 {
                    ""
                } else {
                    "s"
                }
            ),
            theme.style(Role::Warning),
        );
    }
    if state.is_working() {
        return activity_line(state, width);
    }
    if let Some(at) = state.reconnect_at {
        let wait = at
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
            + 1;
        return Line::from(vec![
            Span::styled(
                format!("{} ", motion::spinner()),
                theme.style(Role::Warning).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("Reconnecting to the gateway · next try in {wait}s · Ctrl-C exits"),
                theme.style(Role::Warning),
            ),
        ]);
    }
    if state.editor.is_some() && !state.editor_focused() {
        return Line::styled(
            "Ctrl+] editor · Enter send · / commands · @ files",
            theme.style(Role::Muted),
        );
    }
    Line::styled(UiCatalog::COMPOSER_HINT, theme.style(Role::Muted))
}

const fn delivery_label(delivery: ActiveMessageDelivery) -> &'static str {
    match delivery {
        ActiveMessageDelivery::Steer => "steer",
        ActiveMessageDelivery::Queue => "queue",
    }
}

pub(super) fn widget_status(widgets: &[(Arc<str>, Arc<FrontendWidget>)]) -> String {
    widgets
        .iter()
        .flat_map(|(_, item)| [" · ", item.text.as_str()])
        .collect()
}

fn render_picker_menu(frame: &mut Frame<'_>, area: Rect, picker: &super::PickerState) {
    const TITLE: usize = 0;
    const SEARCH: usize = 1;
    const MENU: usize = 2;
    const DIVIDER: usize = 3;
    const FOOTER: usize = 4;

    if area.is_empty() {
        return;
    }
    let theme = current();
    let padded = layout::horizontal_inset(area, 1, 16);
    let mut budget = VerticalBudget::<5>::new(padded.height);
    budget.grant(SEARCH, 1);
    budget.grant(MENU, 1);
    budget.grant(TITLE, 1);
    budget.grant(FOOTER, 1);
    budget.grant(DIVIDER, 1);
    budget.fill(MENU);
    let [
        title_area,
        search_area,
        menu_area,
        divider_area,
        footer_area,
    ] = budget.split(padded);

    if !title_area.is_empty() {
        frame.render_widget(Paragraph::new(page_title(&picker.title)), title_area);
    }
    if !search_area.is_empty() {
        let query = terminal_text(&picker.query);
        layout::render_single_line_input(
            frame,
            search_area,
            &query,
            "Type to filter",
            theme.style(Role::Text),
            theme.style(Role::Muted),
            true,
        );
    }

    let items = picker_menu_items(picker);
    if !menu_area.is_empty() {
        render_menu(frame, menu_area, &items, picker.selected, true);
    }
    if !divider_area.is_empty() {
        frame.render_widget(
            Paragraph::new(rule_with_counter(
                divider_area.width,
                None,
                picker.selected,
                items.len(),
            )),
            divider_area,
        );
    }
    if !footer_area.is_empty() {
        let esc_label = if picker.query.is_empty() {
            "close"
        } else {
            "clear"
        };
        let mut keys = vec![("enter", "open")];
        if picker
            .selected_option()
            .is_some_and(|option| option.secondary.is_some())
        {
            keys.push(("del", "delete"));
        }
        keys.push(("esc", esc_label));
        keys.push(("↑/↓", "select"));
        frame.render_widget(Paragraph::new(key_legend(&keys)), footer_area);
    }
}

fn picker_menu_items(picker: &super::PickerState) -> Vec<MenuItem> {
    picker
        .matching_options()
        .map(|option| {
            let description = if !option.shows_detail || option.detail.is_empty() {
                terminal_text(&option.description)
            } else {
                terminal_text(&format!("{} · {}", option.description, option.detail))
            };
            MenuItem {
                value: String::new(),
                label: terminal_text(&option.label),
                description: description.into(),
                requires_arguments: false,
            }
        })
        .collect()
}

fn render_picker_popup(frame: &mut Frame<'_>, picker: &super::PickerState) {
    let area = popup::centered_area(frame.area(), POPUP_WIDTH_PCT, POPUP_HEIGHT_PCT);
    if area.width < 3 || area.height < 3 {
        return;
    }
    let theme = current();
    let block = Block::bordered()
        .style(theme.style(Role::Canvas))
        .border_style(theme.border(true));
    let inner = popup::render(frame, area, block);
    render_picker_menu(frame, inner, picker);
}

fn render_menu(
    frame: &mut Frame<'_>,
    area: Rect,
    items: &[MenuItem],
    selected: usize,
    striped: bool,
) {
    let theme = current();
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled("  no matches", theme.style(Role::Muted))),
            area,
        );
        return;
    }
    let name_width = items
        .iter()
        .map(|item| item.label.chars().count())
        .max()
        .unwrap_or_default();
    let visible_rows = usize::from(area.height);
    let start = selected.saturating_add(1).saturating_sub(visible_rows);
    let width = usize::from(area.width);
    let lines = items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .enumerate()
        .map(|(slot, (index, item))| {
            let is_selected = index == selected;
            let stripe = striped && slot % 2 == 1;
            let row_bg = if is_selected {
                theme.selection_bar()
            } else if stripe {
                theme.row_stripe()
            } else {
                Style::default()
            };
            let style = if is_selected {
                theme.selection_bar()
            } else if stripe {
                theme.row_stripe().patch(theme.style(Role::Text))
            } else {
                theme.style(Role::Text)
            };
            let description_style = if is_selected {
                theme.selection_bar_muted()
            } else if stripe {
                theme.row_stripe().patch(theme.style(Role::Muted))
            } else {
                theme.style(Role::Muted)
            };
            let mut spans = vec![
                Span::styled(if is_selected { CHEVRON_PREFIX } else { "  " }, style),
                Span::styled(
                    format!(
                        "{:<width$}",
                        terminal_text(&item.label),
                        width = name_width + 2
                    ),
                    style,
                ),
                Span::styled(terminal_text(&item.description), description_style),
            ];
            if is_selected || stripe {
                pad_line(&mut spans, width, row_bg);
            }
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), area);
}

fn display_value(value: &str) -> String {
    terminal_text(value).chars().take(120).collect()
}

fn sentence_case(value: &str) -> String {
    let mut value = terminal_text(value).replace(['_', '-'], " ");
    if let Some(first) = value.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    value
}
