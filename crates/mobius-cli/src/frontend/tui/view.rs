use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use diffy::Line as DiffLine;
use diffy::Patch;
use mobius::protocol::unified_diff_files;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use super::{
    PreviewContent, RenderedTranscript, TranscriptEntry, TranscriptTone, TuiState,
    attachment_label, cards, dither, highlight, markdown, motion,
};
use crate::frontend::catalog::{MenuItem, UiCatalog};
use crate::frontend::dashboard::centered_area;
use crate::frontend::terminal::{borrow_line, terminal_text};
use crate::frontend::theme::{LOGO, Role, current};
use mobius::protocol::{
    ActiveMessageDelivery, FrontendBlockFormat, FrontendBlockRole, FrontendSlot, FrontendTone,
    FrontendWidget,
};
use ratatui::symbols::border;

const MAX_MENU_ROWS: usize = 6;
const COMPOSER_PROMPT: &str = "» ";
const AGENT_MARKER: &str = "• ";
/// The reasoning marker: dense braille, read as a thought rather than a statement.
const REASONING_MARKER: &str = "⠿ ";
/// A finished tool row, and one that failed.
const DONE_MARKER: &str = "■ ";
const FAILED_MARKER: &str = "✕ ";
/// Your messages lead with this bar instead of their stored "› " prefix.
const USER_BAR: &str = "▍ ";
const USER_PREFIX: &str = "› ";
/// The composer's rim: braille dots on every side, matching the decision cards.
const DOTTED: border::Set<'static> = border::Set {
    top_left: "⢀",
    top_right: "⡀",
    bottom_left: "⠈",
    bottom_right: "⠁",
    vertical_left: "⢸",
    vertical_right: "⡇",
    horizontal_top: "⡀",
    horizontal_bottom: "⠁",
};
const WELCOME_MIN_TEXT_WIDTH: usize = 24;
const WELCOME_RULE_WIDTH: u16 = 64;
/// Columns of the sweeping loader at the start of the activity row.
const LOADER_COLUMNS: u16 = 8;
/// The narrowest step label worth keeping the key hints beside.
const MIN_ACTIVITY_LABEL_WIDTH: usize = 12;

pub(super) fn render(frame: &mut Frame<'_>, state: &mut TuiState, catalog: &UiCatalog) {
    let theme = current();
    frame.render_widget(
        Block::default().style(theme.style(Role::Canvas)),
        frame.area(),
    );
    let reference_suggestions = state
        .picker
        .is_none()
        .then(|| {
            state
                .reference_suggestions(catalog)
                .map(|(_, matches)| matches.len())
        })
        .flatten();
    let slash_suggestions = (state.picker.is_none() && reference_suggestions.is_none())
        .then(|| state.slash_suggestions(catalog))
        .flatten();
    let menu_height = reference_suggestions
        .or_else(|| slash_suggestions.as_ref().map(Vec::len))
        .map_or(0, |length| {
            u16::try_from(length.clamp(1, MAX_MENU_ROWS)).unwrap_or(0)
        });
    let (input, cursor_end) = marked_input(state);
    let inner_width = frame.area().width.saturating_sub(2).max(1);
    let input_rows = Paragraph::new(input.as_str())
        .wrap(Wrap { trim: false })
        .line_count(inner_width);
    let max_composer_height = frame
        .area()
        .height
        .saturating_sub(menu_height.saturating_add(3))
        .max(3);
    let composer_height = u16::try_from(input_rows)
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .clamp(3, max_composer_height);
    let input_row = input_cursor_row(input.get(..cursor_end).unwrap_or(&input), inner_width);
    let [
        transcript_area,
        menu_area,
        header_area,
        composer_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(menu_height),
        Constraint::Length(1),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_transcript(frame, state, transcript_area);
    if reference_suggestions.is_some()
        && let Some((_, _, suggestions)) = &state.reference_cache
    {
        state.reference_selection = state
            .reference_selection
            .min(suggestions.len().saturating_sub(1));
        render_menu(frame, menu_area, suggestions, state.reference_selection);
    } else if let Some(suggestions) = slash_suggestions {
        state.slash_selection = state
            .slash_selection
            .min(suggestions.len().saturating_sub(1));
        render_menu(frame, menu_area, &suggestions, state.slash_selection);
    }
    frame.render_widget(
        Paragraph::new(composer_header_line(state, header_area.width)),
        header_area,
    );
    frame.render_widget(
        Paragraph::new(input)
            .style(theme.style(Role::Text))
            .block(
                Block::bordered()
                    .border_set(DOTTED)
                    .border_style(theme.style(Role::Neutral))
                    .title(composer_title(state)),
            )
            .scroll((
                input_row.saturating_sub(composer_height.saturating_sub(3)),
                0,
            ))
            .wrap(Wrap { trim: false }),
        composer_area,
    );
    render_footer(frame, state, footer_area);
    if let Some(picker) = state.picker.as_mut() {
        picker.selected = picker.selected.min(picker.match_count().saturating_sub(1));
        render_picker_popup(frame, picker);
    }
}

fn render_transcript(frame: &mut Frame<'_>, state: &mut TuiState, area: Rect) {
    if matches!(
        state.preview.as_ref().map(|p| &p.content),
        Some(PreviewContent::LiveTranscript)
    ) {
        return;
    }
    render_reader(frame, state, area, false);
}

fn render_reader(frame: &mut Frame<'_>, state: &mut TuiState, area: Rect, preview: bool) {
    let mut tail = Vec::new();
    append_live_decorations(&mut tail, state, !state.transcript.is_empty(), area.width);
    if state.transcript.is_empty() && tail.is_empty() {
        tail = welcome_lines(state, area.width);
    }
    let viewport = match (preview, state.preview.as_mut()) {
        (true, Some(preview)) => &mut preview.viewport,
        _ => &mut state.transcript_viewport,
    };
    state.pending_prepend_entries = 0;
    state.reader.render(
        frame,
        area,
        &state.transcript,
        viewport,
        tail,
        motion::enabled(),
    );
}

#[cfg(test)]
pub(super) fn live_transcript_lines(
    state: &mut TuiState,
    start: usize,
    width: u16,
) -> Vec<Line<'static>> {
    let previous_group = start
        .checked_sub(1)
        .and_then(|index| state.transcript.get(index))
        .and_then(|entry| entry.group.clone());
    let mut lines = transcript_lines(
        state.transcript.iter_mut().skip(start),
        width,
        previous_group,
        start > 0,
    );
    let has_content = !lines.is_empty();
    append_live_decorations(&mut lines, state, has_content, width);
    if lines.is_empty() {
        lines = welcome_lines(state, width);
    }
    lines
}

fn live_window(
    state: &mut TuiState,
    width: u16,
    height: u16,
    preview: bool,
) -> (Vec<Line<'_>>, u16) {
    let (content_height, has_transcript) = transcript_height(&mut state.transcript, width);
    let mut decorations = Vec::new();
    let has_content = has_transcript;
    append_live_decorations(&mut decorations, state, has_content, width);
    if !has_content && decorations.is_empty() {
        decorations = welcome_lines(state, width);
    }
    if !preview && state.pending_prepend_entries > 0 {
        let count = state.pending_prepend_entries.min(state.transcript.len());
        state.pending_prepend_entries = 0;
        let mut added_rows = 0_usize;
        for (index, (separator, rendered)) in rendered_entries(&mut state.transcript, width)
            .take(count + 1)
            .enumerate()
        {
            if index < count {
                if separator != Separator::None {
                    added_rows = added_rows.saturating_add(1);
                }
                added_rows = added_rows.saturating_add(rendered.height);
            } else if separator != Separator::None {
                // The first previously visible entry now has a separator separating it from the
                // prepended history.
                added_rows = added_rows.saturating_add(1);
            }
        }
        if state.transcript_viewport.scroll != usize::MAX {
            state.transcript_viewport.scroll =
                state.transcript_viewport.scroll.saturating_add(added_rows);
        }
    }
    let tail = decorations;
    let viewport = match state.preview.as_mut() {
        Some(open) if preview => &mut open.viewport,
        Some(_) | None => &mut state.transcript_viewport,
    };
    render_transcript_window(
        &mut state.transcript,
        width,
        viewport,
        height,
        tail,
        content_height,
    )
}

fn append_live_decorations(
    lines: &mut Vec<Line<'static>>,
    state: &TuiState,
    has_content: bool,
    width: u16,
) {
    let mut has_content = has_content;
    for (capability, item) in state
        .widgets
        .iter()
        .filter(|(_, item)| item.slot == FrontendSlot::TranscriptTail)
    {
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
    if let Some(request) = state.approval() {
        if has_content {
            lines.push(Line::default());
        }
        cards::push_approval_card(lines, state, request, width);
    } else if let Some(question) = state.inline_question() {
        if has_content {
            lines.push(Line::default());
        }
        cards::push_question_card(lines, state, question, width);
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
                window.push(*height, || spinning_marker(line, rendered.appeared));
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
        let (first, role) = if matches!(entry.tone, TranscriptTone::Reasoning) {
            (REASONING_MARKER, Role::Reasoning)
        } else {
            (AGENT_MARKER, Role::Accent)
        };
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
                    appeared: None,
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
            appeared: entry.appeared.filter(|_| spinner),
        },
    ));
}

/// A running tool's label stays readable; only its adjacent activity mark animates.
fn spinning_marker<'a>(line: &'a Line<'_>, _appeared: Option<Instant>) -> Line<'a> {
    let mut line = borrow_line(line);
    if let Some(marker) = line.spans.first_mut() {
        marker.content = format!("{} ", motion::spinner()).into();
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

pub(super) fn render_preview(frame: &mut Frame<'_>, state: &mut TuiState) {
    if let Some(preview) = state.preview.as_mut()
        && let PreviewContent::Diff(browser) = &mut preview.content
    {
        browser.render(frame, frame.area(), &preview.title);
        return;
    }
    let theme = current();
    let area = centered_area(frame.area(), 92, 88);
    if area.width < 3 || area.height < 3 {
        return;
    }
    frame.render_widget(Clear, area);
    let (title, live) = {
        let Some(preview) = state.preview.as_ref() else {
            return;
        };
        let has_older = matches!(&preview.content, PreviewContent::Snapshot(snapshot) if snapshot.next.is_some());
        let older_hint = if has_older { " · O older" } else { "" };
        let title = if preview.subtitle.is_empty() {
            format!("{}{older_hint}", preview.title)
        } else {
            format!("{}{older_hint} · {}", preview.title, preview.subtitle)
        };
        let live = matches!(&preview.content, PreviewContent::LiveTranscript);
        (title, live)
    };
    let block = Block::bordered()
        .style(theme.style(Role::Canvas))
        .border_style(theme.style(Role::Info))
        .title(Line::styled(
            format!(" {title} · ↑↓/PgUp/PgDn scroll · drag to copy · Esc/Ctrl+T close "),
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    if live {
        frame.render_widget(block, area);
        render_reader(frame, state, inner, true);
        return;
    }
    let (lines, scroll) = if live {
        live_window(state, inner.width, inner.height, true)
    } else {
        snapshot_preview_window(state, inner.width, inner.height)
    };
    let paragraph = Paragraph::new(Text::from(lines))
        .wrap(Wrap { trim: false })
        .block(block)
        .scroll((scroll, 0));

    frame.render_widget(paragraph, area);
}

fn snapshot_preview_window(state: &mut TuiState, width: u16, height: u16) -> (Vec<Line<'_>>, u16) {
    let Some(preview) = state.preview.as_mut() else {
        return (Vec::new(), 0);
    };
    let PreviewContent::Snapshot(snapshot) = &mut preview.content else {
        return (Vec::new(), 0);
    };
    let (content_height, has_transcript) = transcript_height(&mut snapshot.transcript, width);
    let mut tail = Vec::new();
    if !has_transcript {
        tail.push(Line::styled(
            "No transcript events.",
            current().style(Role::Muted),
        ));
    }
    render_transcript_window(
        &mut snapshot.transcript,
        width,
        &mut preview.viewport,
        height,
        tail,
        content_height,
    )
}

#[cfg(test)]
pub(super) fn transcript_lines<'a>(
    entries: impl Iterator<Item = &'a mut TranscriptEntry>,
    width: u16,
    mut previous_group: Option<super::BlockKey>,
    mut has_previous: bool,
) -> Vec<Line<'static>> {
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

fn push_markdown(
    lines: &mut Vec<Line<'static>>,
    rendered: impl IntoIterator<Item = Line<'static>>,
    tone: TranscriptTone,
) {
    let (first, role) = if matches!(tone, TranscriptTone::Reasoning) {
        (REASONING_MARKER, Role::Reasoning)
    } else {
        (AGENT_MARKER, Role::Accent)
    };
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
    let path = crate::frontend::terminal::terminal_line(raw_path);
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
        Span::styled(path, theme.style(Role::Code)),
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
            let (old_number, new_number, sign, sign_role, background, content) = match line {
                DiffLine::Insert(content) => {
                    let number = new_line;
                    new_line += 1;
                    (
                        String::new(),
                        number.to_string(),
                        "+",
                        Role::Success,
                        None,
                        content,
                    )
                }
                DiffLine::Delete(content) => {
                    let number = old_line;
                    old_line += 1;
                    (
                        number.to_string(),
                        String::new(),
                        "-",
                        Role::Error,
                        None,
                        content,
                    )
                }
                DiffLine::Context(content) => {
                    let numbers = (old_line.to_string(), new_line.to_string());
                    old_line += 1;
                    new_line += 1;
                    (numbers.0, numbers.1, " ", Role::Text, None, content)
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
            if let Some(background) = background {
                line = line.style(Style::default().bg(background));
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

fn transcript_role(tone: TranscriptTone) -> Role {
    match tone {
        TranscriptTone::Assistant | TranscriptTone::User => Role::Text,
        TranscriptTone::Reasoning => Role::Reasoning,
        TranscriptTone::Neutral => Role::Neutral,
        TranscriptTone::Success => Role::Success,
        TranscriptTone::Warning => Role::Warning,
        TranscriptTone::Error => Role::Error,
    }
}

/// The chat header shown before the first message: the dithered loop beside the name and the
/// Bot's summary, over a rule that fades out to the right.
fn welcome_lines(state: &TuiState, width: u16) -> Vec<Line<'static>> {
    let theme = current();
    let mut summary = state.agent_summary.lines().map(terminal_text);
    let heading = summary.next().unwrap_or_default();
    let heading = heading
        .strip_prefix("MÖBIUS ")
        .unwrap_or(&heading)
        .to_owned();
    let details = summary.next().unwrap_or_default();
    let name = Span::styled(
        "möbius",
        theme.style(Role::Text).add_modifier(Modifier::BOLD),
    );
    let logo_columns = LOGO[0].len();
    if usize::from(width) < logo_columns + WELCOME_MIN_TEXT_WIDTH {
        return vec![Line::from(vec![
            name,
            Span::styled(format!(" {heading}"), theme.style(Role::Muted)),
        ])];
    }
    let mark = |row: &[(&'static str, Role); 6]| {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(
            row.iter()
                .map(|(cell, role)| Span::styled(*cell, theme.style(*role))),
        );
        spans.push(Span::raw("  "));
        spans
    };
    let mut top = mark(&LOGO[0]);
    top.push(name);
    top.push(Span::styled(
        format!("  {heading}"),
        theme.style(Role::Muted),
    ));
    let mut bottom = mark(&LOGO[1]);
    bottom.push(Span::styled(details, theme.style(Role::Muted)));
    vec![
        Line::from(top),
        Line::from(bottom),
        Line::default(),
        Line::styled(
            dither::trailing_rule(width.min(WELCOME_RULE_WIDTH)),
            theme.style(Role::Neutral),
        ),
    ]
}

fn tone_role(tone: FrontendTone) -> Role {
    match tone {
        FrontendTone::Neutral => Role::Neutral,
        FrontendTone::Success => Role::Success,
        FrontendTone::Warning => Role::Warning,
        FrontendTone::Error => Role::Error,
    }
}

fn marked_input(state: &TuiState) -> (String, usize) {
    let (mut input, cursor) = state.visible_input();
    input.insert(cursor, '█');
    let mut marked = state
        .composer
        .attachments
        .iter()
        .map(attachment_label)
        .collect::<Vec<_>>()
        .join(" · ");
    if !marked.is_empty() {
        marked.push('\n');
    }
    marked.push_str(COMPOSER_PROMPT);
    let cursor_end = marked.len() + cursor + '█'.len_utf8();
    marked.push_str(&input);
    (marked, cursor_end)
}

fn input_cursor_row(input_through_cursor: &str, width: u16) -> u16 {
    let rows = Paragraph::new(input_through_cursor)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1));
    u16::try_from(rows.saturating_sub(1)).unwrap_or(u16::MAX)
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
    for (_, item) in widgets
        .iter()
        .filter(|(_, item)| item.slot == slot && item.shows_slot_indicator())
    {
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

fn composer_title(state: &TuiState) -> Line<'static> {
    let theme = current();
    let (status, role) = if state.approval().is_some() {
        ("approval", Role::Warning)
    } else if state.disconnected {
        ("disconnected", Role::Error)
    } else if state.is_working() {
        ("working", Role::Accent)
    } else {
        ("ready", Role::Accent)
    };
    Line::styled(format!(" mobius · {status} "), theme.style(role))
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
    let loader = if motion::enabled() {
        format!("{} ", dither::sweep(LOADER_COLUMNS, motion::elapsed()))
    } else {
        "◌ ".into()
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
        Span::styled(loader, theme.style(Role::Accent)),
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
    let [header_area, menu_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(Line::styled(
            if picker.query.is_empty() {
                format!("  {}", picker.title)
            } else {
                format!(
                    "  {} · filter: {}",
                    picker.title,
                    terminal_text(&picker.query)
                )
            },
            current().style(Role::Accent).add_modifier(Modifier::BOLD),
        )),
        header_area,
    );
    let items = picker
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
        .collect::<Vec<_>>();
    render_menu(frame, menu_area, &items, picker.selected);
}

fn render_picker_popup(frame: &mut Frame<'_>, picker: &super::PickerState) {
    let area = centered_area(frame.area(), 86, 70);
    if area.width < 3 || area.height < 3 {
        return;
    }
    let theme = current();
    frame.render_widget(Clear, area);
    let delete_hint = if picker
        .selected_option()
        .is_some_and(|option| option.secondary.is_some())
    {
        " · Del delete"
    } else {
        ""
    };
    let block = Block::bordered()
        .style(theme.style(Role::Canvas))
        .border_style(theme.style(Role::Info))
        .title(Line::styled(
            format!(
                " ↑↓ select · type to filter · Enter open{delete_hint} · {} ",
                if picker.query.is_empty() {
                    "Esc close"
                } else {
                    "Esc clear, again to close"
                }
            ),
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    render_picker_menu(frame, inner, picker);
}

fn render_menu(frame: &mut Frame<'_>, area: Rect, items: &[MenuItem], selected: usize) {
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
    let lines = items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .map(|(index, item)| {
            let is_selected = index == selected;
            let style = if is_selected {
                theme.style(Role::Selection)
            } else {
                theme.style(Role::Text)
            };
            let description_style = if is_selected {
                style
            } else {
                theme.style(Role::Muted)
            };
            Line::from(vec![
                Span::styled(if is_selected { "› " } else { "  " }, style),
                Span::styled(
                    format!(
                        "{:<width$}",
                        terminal_text(&item.label),
                        width = name_width + 2
                    ),
                    style,
                ),
                Span::styled(terminal_text(&item.description), description_style),
            ])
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
