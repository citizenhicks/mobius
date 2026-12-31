//! Document-owned scrolling and selection. Screen wrapping is presentation, never source text.
//! Selection pins the displayed revision, while the gateway continues updating canonical history.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Padding, Paragraph};

use super::{TranscriptEntry, TranscriptTone, Viewport, markdown, motion};
use crate::frontend::catalog::UiAction;
use crate::frontend::theme::{MESSAGE_INSET, Role, current};
use mobius::protocol::{FrontendBlockFormat, FrontendBlockRole};

pub(super) fn next_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

const fn is_tool(role: Option<FrontendBlockRole>) -> bool {
    matches!(
        role,
        Some(FrontendBlockRole::Tool | FrontendBlockRole::WebSearch)
    )
}

const fn is_foldable(role: Option<FrontendBlockRole>, tone: TranscriptTone) -> bool {
    is_tool(role) || matches!(tone, TranscriptTone::Reasoning)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Anchor {
    entry: u64,
    offset: usize,
}

struct Selection {
    cells: Vec<Arc<Cell>>,
    start: Anchor,
    end: Anchor,
    dragging: bool,
}

impl Selection {
    fn position(&self, anchor: Anchor) -> Option<(usize, usize)> {
        self.cells
            .iter()
            .position(|cell| cell.id == anchor.entry)
            .map(|index| (index, anchor.offset))
    }

    fn ordered_bounds(&self) -> Option<((usize, usize), (usize, usize))> {
        let a = self.position(self.start)?;
        let b = self.position(self.end)?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }
}

struct Row {
    entry: u64,
    range: Range<usize>,
    line: Line<'static>,
    /// Exclusive end columns relative to the text and logical byte ranges for each grapheme.
    hits: Vec<(u16, Range<usize>)>,
    kind: RowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Text,
    Padding,
    Disclosure(Disclosure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disclosure {
    Group(u64),
    Entry(u64),
}

impl Disclosure {
    const fn entry(self) -> u64 {
        match self {
            Self::Group(entry) | Self::Entry(entry) => entry,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollAnchor {
    start: Anchor,
    kind: RowKind,
}

impl ScrollAnchor {
    const fn from_row(row: &Row) -> Self {
        Self {
            start: Anchor {
                entry: row.entry,
                offset: row.range.start,
            },
            kind: row.kind,
        }
    }

    fn matches(self, row: &Row) -> bool {
        row.kind == self.kind
            && row.entry == self.start.entry
            && (row.range.start == self.start.offset || row.range.contains(&self.start.offset))
    }
}

struct CellColumns {
    inset: u16,
    marker: u16,
    body: u16,
}

impl CellColumns {
    fn new(tone: TranscriptTone, width: u16) -> Self {
        const MARKER: u16 = 2;
        // A narrow prompt drops decoration before it crowds out a double-width grapheme.
        let user = tone == TranscriptTone::User;
        let marker = if user && width < MARKER + 2 {
            0
        } else {
            MARKER
        };
        let inset = if user && width >= MARKER + 2 * MESSAGE_INSET + 2 {
            MESSAGE_INSET
        } else {
            0
        };
        Self {
            inset,
            marker,
            body: width.saturating_sub(marker + 2 * inset).max(1),
        }
    }
}

#[derive(Default)]
struct StreamLayout {
    cache: markdown::StreamCache,
    logical: Vec<markdown::RenderedLine>,
    /// Byte length in `Cell::text`, row count in `Cell::rows`, and link count in `Cell::links`
    /// before each logical line.
    line_starts: Vec<(usize, usize, usize)>,
}

struct Cell {
    id: u64,
    source: Arc<str>,
    title: Option<Arc<str>>,
    detail: Option<Arc<str>>,
    format: FrontendBlockFormat,
    tone: TranscriptTone,
    clock: bool,
    timestamp: Option<Arc<str>>,
    pending: bool,
    tool: bool,
    body_ready: bool,
    width: u16,
    text: String,
    links: Vec<markdown::LinkSpan>,
    rows: Vec<Arc<Row>>,
}

impl Cell {
    fn matches(&self, entry: &TranscriptEntry, width: u16) -> bool {
        let timestamp = entry_inline_timestamp(entry);
        self.width == width
            && self.source.as_ref() == entry.text.as_str()
            && self.title.as_deref() == entry.title.as_deref()
            && self.detail.as_deref() == entry.detail.as_deref()
            && self.format == entry.format
            && self.tone == entry.tone
            && self.clock == is_clock_entry(entry)
            && self.timestamp.as_deref() == timestamp.as_deref()
            && self.pending == entry.pending
            && self.tool == is_tool(entry.role)
    }

    fn build(
        entry: &TranscriptEntry,
        width: u16,
        expanded: bool,
        previous: Option<&Self>,
        streams: &mut HashMap<u64, StreamLayout>,
    ) -> Self {
        let tool = is_tool(entry.role);
        let foldable = is_foldable(entry.role, entry.tone);
        let timestamp = entry_inline_timestamp(entry);
        let base = current().style(match entry.tone {
            TranscriptTone::Reasoning => Role::Reasoning,
            TranscriptTone::Error => Role::Error,
            TranscriptTone::Warning => Role::Warning,
            _ if tool => Role::Neutral,
            _ => Role::Text,
        });
        let source = if matches!(entry.tone, TranscriptTone::User) {
            entry.text.strip_prefix("› ").unwrap_or(&entry.text)
        } else {
            &entry.text
        };
        let wrap_width = CellColumns::new(entry.tone, width).body;
        let body_ready = !foldable || expanded;
        let streamable = !tool
            && body_ready
            && matches!(
                entry.tone,
                TranscriptTone::Assistant | TranscriptTone::Reasoning
            )
            && entry.format != FrontendBlockFormat::UnifiedDiff
            && entry.title.is_none()
            && entry.detail.is_none()
            && !source.is_empty();
        let (text, links, mut rows) = if streamable {
            build_streaming_markdown(
                entry,
                source,
                base,
                (width, wrap_width),
                timestamp.is_some(),
                previous,
                streams.entry(entry.serial).or_default(),
            )
        } else {
            streams.remove(&entry.serial);
            if body_ready {
                build_static_content(entry, source, base, tool, wrap_width)
            } else {
                Default::default()
            }
        };
        if let Some(ts) = timestamp.as_deref() {
            append_inline_timestamp(&mut rows, entry.serial, text.len(), wrap_width, ts);
        }
        Self {
            id: entry.serial,
            source: Arc::from(entry.text.as_str()),
            title: entry.title.as_deref().map(Arc::from),
            detail: entry.detail.as_deref().map(Arc::from),
            format: entry.format,
            tone: entry.tone,
            clock: is_clock_entry(entry),
            timestamp: timestamp.map(Arc::from),
            pending: entry.pending,
            tool,
            body_ready,
            width,
            text,
            links,
            rows,
        }
    }

    const fn is_clock(&self) -> bool {
        self.clock
    }

    const fn is_reasoning(&self) -> bool {
        matches!(self.tone, TranscriptTone::Reasoning)
    }

    const fn is_foldable(&self) -> bool {
        self.tool || self.is_reasoning()
    }

    const fn is_groupable(&self) -> bool {
        (self.tool && !self.clock) || self.is_reasoning()
    }

    fn tool_label(&self) -> &str {
        self.title
            .as_deref()
            .or_else(|| self.source.lines().next())
            .filter(|s| !s.is_empty())
            .unwrap_or("Tool call")
    }

    fn activity_label(&self, live: bool) -> Cow<'_, str> {
        if self.tool {
            return Cow::Borrowed(self.tool_label());
        }
        if live
            && let Some(latest) = mobius::protocol::latest_reasoning_summary(&self.source, |line| {
                Some(line.replace("**", "").into())
            })
        {
            return Cow::Owned(latest);
        }
        Cow::Owned(first_reasoning_line(&self.source))
    }

    fn call_heading(&self, width: u16) -> Arc<Row> {
        let theme = current();
        if self.is_clock() {
            let marker_role = if self.pending {
                Role::Warm
            } else {
                Role::Muted
            };
            let spans = vec![
                Span::styled("◷ ", theme.style(marker_role)),
                Span::styled(self.tool_label().to_owned(), theme.style(Role::Muted)),
            ];
            return disclosure_row(Disclosure::Entry(self.id), Line::from(spans));
        }
        if self.is_reasoning() {
            let summary = first_reasoning_line(&self.source);
            let label = if summary.is_empty() {
                "Thinking"
            } else {
                &summary
            };
            let text = crate::frontend::terminal::truncate_width(
                label,
                usize::from(width).saturating_sub(4),
            );
            return disclosure_row(
                Disclosure::Entry(self.id),
                Line::from(vec![
                    Span::styled("▸ ", theme.style(Role::AccentStrong)),
                    Span::styled(motion::HALF_MOON, theme.style(Role::ThinkingSand)),
                    Span::styled(text, theme.style(Role::Reasoning)),
                ]),
            );
        }
        let (status, status_role) = match self.tone {
            TranscriptTone::Error => (Some("failed · "), Role::Error),
            TranscriptTone::Warning => (Some("warning · "), Role::Warning),
            _ if self.pending => (Some("running · "), Role::Warm),
            _ => (None, Role::AccentStrong),
        };
        let mut spans = vec![Span::styled("▸ ", theme.style(status_role))];
        if let Some(status) = status {
            spans.push(Span::styled(status, theme.style(status_role)));
        }
        let label = self.tool_label();
        match (status, label.split_once(" · ")) {
            (Some(_), _) => spans.push(Span::styled(label.to_owned(), theme.style(status_role))),
            (None, Some((name, summary))) => {
                spans.push(Span::styled(name.to_owned(), theme.style(Role::Info)));
                spans.push(Span::styled(
                    format!(" · {summary}"),
                    theme.style(Role::Neutral),
                ));
            }
            (None, None) => spans.push(Span::styled(label.to_owned(), theme.style(Role::Info))),
        }
        disclosure_row(Disclosure::Entry(self.id), Line::from(spans))
    }

    fn append_rows(&self, rows: &mut Vec<Arc<Row>>, area: Rect, expanded: bool) {
        if self.is_foldable() && !expanded {
            rows.push(self.call_heading(area.width));
            return;
        }
        if !rows.is_empty() && !self.is_foldable() {
            rows.push(Arc::new(blank()));
        }
        let padded = self.tone == TranscriptTone::User && area.height >= 3 && !self.rows.is_empty();
        if padded {
            rows.push(padding_row(self.id, 0));
        }
        append_cell_rows(rows, self, area.width);
        if padded {
            rows.push(padding_row(self.id, self.text.len()));
        }
        if self.is_foldable() {
            let theme = current();
            rows.push(disclosure_row(
                Disclosure::Entry(self.id),
                Line::from(vec![
                    Span::styled("▾ ", theme.style(Role::AccentStrong)),
                    Span::styled("Hide details", theme.style(Role::Neutral)),
                ]),
            ));
        }
    }

    fn marker(&self, animated: bool) -> Span<'static> {
        let (symbol, role) = match (self.tool, self.tone) {
            (true, _) if self.is_clock() => (
                "◷ ",
                if self.pending {
                    Role::Warm
                } else {
                    Role::Muted
                },
            ),
            (true, _) if self.pending && animated => (motion::spinner_marker(), Role::Warm),
            (true, _) if self.pending => ("◌ ", Role::Warm),
            (true, TranscriptTone::Error) => ("✕ ", Role::Error),
            (true, TranscriptTone::Warning) => ("■ ", Role::Warning),
            (true, _) => ("■ ", Role::AccentStrong),
            (false, TranscriptTone::User) => ("› ", Role::Accent),
            (false, TranscriptTone::Reasoning) => (
                motion::thinking_marker(animated && self.pending),
                Role::ThinkingSand,
            ),
            (false, TranscriptTone::Error) => ("• ", Role::Error),
            (false, TranscriptTone::Warning) => ("• ", Role::Warning),
            (false, TranscriptTone::Success) => ("• ", Role::Success),
            (false, _) => ("• ", Role::Accent),
        };
        let style = if !self.tool && self.tone == TranscriptTone::User {
            current().style(role).add_modifier(Modifier::BOLD)
        } else {
            current().style(role)
        };
        Span::styled(symbol, style)
    }

    fn payload(&self) -> String {
        let mut parts = Vec::new();
        if self.tool {
            if let Some(title) = self.title.as_deref() {
                parts.push(title);
            }
            if let Some(detail) = self.detail.as_deref() {
                parts.push(detail);
            }
        }
        let body = if self.tone == TranscriptTone::User {
            self.source.strip_prefix("› ").unwrap_or(&self.source)
        } else {
            &self.source
        };
        parts.push(body);
        parts.join("\n")
    }
}

fn is_clock_entry(entry: &TranscriptEntry) -> bool {
    is_tool(entry.role)
        && entry.symbol == Some(mobius::protocol::FrontendSymbol::Clock)
        && entry.tone != TranscriptTone::Error
}

fn entry_inline_timestamp(entry: &TranscriptEntry) -> Option<String> {
    if entry.pending || !entry.inline_timestamp {
        return None;
    }
    crate::frontend::terminal::compact_timestamp(entry.recorded_at_ms?)
}

/// Appends a visual-only muted timestamp span to the last text row (or adds a trailing row
/// when the last row lacks room), leaving `Row::hits` untouched so copy/selection stays clean.
fn append_inline_timestamp(
    rows: &mut Vec<Arc<Row>>,
    entry_id: u64,
    end_offset: usize,
    wrap_width: u16,
    timestamp: &str,
) {
    let style = current().style(Role::Muted);
    let inline = format!("  {timestamp}");
    let inline_width = Span::raw(inline.as_str()).width();
    if let Some(last) = rows.last_mut().and_then(Arc::get_mut)
        && last.kind == RowKind::Text
        && last.line.width().saturating_add(inline_width) <= usize::from(wrap_width)
    {
        last.line.push_span(Span::styled(inline, style));
    } else if !rows.is_empty() {
        rows.push(Arc::new(Row {
            entry: entry_id,
            range: end_offset..end_offset,
            line: Line::styled(timestamp.to_owned(), style),
            hits: Vec::new(),
            kind: RowKind::Text,
        }));
    }
}

fn build_streaming_markdown(
    entry: &TranscriptEntry,
    source: &str,
    base: ratatui::style::Style,
    (width, wrap_width): (u16, u16),
    has_timestamp: bool,
    previous: Option<&Cell>,
    stream: &mut StreamLayout,
) -> (String, Vec<markdown::LinkSpan>, Vec<Arc<Row>>) {
    let can_reuse = previous.is_some_and(|prev| {
        prev.width == width
            && prev.tone == entry.tone
            && prev.format == entry.format
            && !prev.tool
            && prev.body_ready
            && prev.timestamp.is_none()
            && prev.title.is_none()
            && prev.detail.is_none()
            && entry.text.starts_with(prev.source.as_ref())
    });
    if !can_reuse {
        stream.cache.clear();
        stream.logical.clear();
        stream.line_starts.clear();
    }
    let mut keep = stream.cache.render_logical_links_into(
        source,
        base,
        usize::from(wrap_width),
        &mut stream.logical,
    );
    if has_timestamp {
        // Rebuild the last logical line so its final `Row` stays uniquely owned for in-place mutation.
        keep = keep.min(stream.line_starts.len().saturating_sub(1));
    }
    let (mut text, mut links, mut rows, start_line) = if can_reuse
        && keep > 0
        && let Some(prev) = previous
    {
        let prefix_bounds = if keep == stream.line_starts.len() {
            Some((prev.text.len(), prev.rows.len(), prev.links.len()))
        } else {
            stream.line_starts.get(keep).copied()
        };
        if let Some((text_len, row_len, link_len)) = prefix_bounds
            && let Some(prefix_text) = prev.text.get(..text_len)
            && let Some(prefix_rows) = prev.rows.get(..row_len)
            && let Some(prefix_links) = prev.links.get(..link_len)
        {
            stream.line_starts.truncate(keep);
            let mut text = String::with_capacity(prefix_text.len().saturating_add(128));
            text.push_str(prefix_text);
            let links = prefix_links
                .iter()
                .map(|link| markdown::LinkSpan {
                    range: link.range.start..link.range.end,
                    href: Arc::clone(&link.href),
                })
                .collect();
            let rows = prefix_rows.iter().map(Arc::clone).collect();
            (text, links, rows, keep)
        } else {
            stream.line_starts.clear();
            (String::new(), Vec::new(), Vec::new(), 0)
        }
    } else {
        stream.line_starts.clear();
        (String::new(), Vec::new(), Vec::new(), 0)
    };
    for (offset_index, line) in stream.logical.iter().skip(start_line).enumerate() {
        let index = start_line + offset_index;
        stream
            .line_starts
            .push((text.len(), rows.len(), links.len()));
        append_logical_line(
            &mut text,
            &mut links,
            &mut rows,
            line,
            index,
            wrap_width,
            entry.serial,
        );
    }
    (text, links, rows)
}

fn build_static_content(
    entry: &TranscriptEntry,
    source: &str,
    base: ratatui::style::Style,
    tool: bool,
    wrap_width: u16,
) -> (String, Vec<markdown::LinkSpan>, Vec<Arc<Row>>) {
    let mut logical = Vec::new();
    let plain = |line: Line<'static>| markdown::RenderedLine {
        line,
        links: Vec::new(),
    };
    if let Some(title) = &entry.title {
        let title_style =
            if tool && !matches!(entry.tone, TranscriptTone::Error | TranscriptTone::Warning) {
                current().style(Role::Info).add_modifier(Modifier::BOLD)
            } else {
                base.add_modifier(Modifier::BOLD)
            };
        logical.push(plain(Line::styled(title.as_str().to_owned(), title_style)));
    }
    if let Some(detail) = &entry.detail {
        let style = current().style(Role::Code);
        logical.extend(
            detail
                .split('\n')
                .map(|s| plain(Line::styled(s.to_owned(), style))),
        );
    }
    if !source.is_empty() {
        if entry.format == FrontendBlockFormat::UnifiedDiff {
            let mut diff_lines = Vec::new();
            if super::view::push_unified_diff(&mut diff_lines, source, usize::from(wrap_width)) {
                logical.extend(diff_lines.into_iter().map(plain));
            } else {
                logical.extend(
                    source
                        .split('\n')
                        .map(|s| plain(Line::styled(s.to_owned(), base))),
                );
            }
        } else if !tool
            && matches!(
                entry.tone,
                TranscriptTone::Assistant | TranscriptTone::Reasoning
            )
        {
            logical.extend(markdown::logical_with_links(
                source,
                base,
                usize::from(wrap_width),
            ));
        } else {
            logical.extend(
                source
                    .split('\n')
                    .map(|s| plain(Line::styled(s.to_owned(), base))),
            );
        }
    }
    let mut text = String::new();
    let mut links = Vec::new();
    let mut rows = Vec::new();
    for (index, line) in logical.iter().enumerate() {
        append_logical_line(
            &mut text,
            &mut links,
            &mut rows,
            line,
            index,
            wrap_width,
            entry.serial,
        );
    }
    (text, links, rows)
}

fn append_logical_line(
    cell_text: &mut String,
    cell_links: &mut Vec<markdown::LinkSpan>,
    cell_rows: &mut Vec<Arc<Row>>,
    rendered: &markdown::RenderedLine,
    index: usize,
    wrap_width: u16,
    entry_id: u64,
) {
    if index > 0 {
        cell_text.push('\n');
    }
    let start = cell_text.len();
    let line = &rendered.line;
    // Code fences have a visual gutter; it is not part of the code being copied.
    let stripped_bytes = line
        .spans
        .first()
        .filter(|span| span.content == "│ ")
        .map_or(0, |span| span.content.len());
    let stripped = (stripped_bytes > 0).then(|| {
        let mut stripped = Line::from(
            line.spans
                .iter()
                .skip(1)
                .map(|span| Span::styled(span.content.as_ref(), span.style))
                .collect::<Vec<_>>(),
        )
        .style(line.style);
        stripped.alignment = line.alignment;
        stripped
    });
    let line = stripped.as_ref().unwrap_or(line);
    for span in &line.spans {
        cell_text.push_str(span.content.as_ref());
    }
    for link in &rendered.links {
        let rel_start = link.range.start.saturating_sub(stripped_bytes);
        let rel_end = link.range.end.saturating_sub(stripped_bytes);
        if rel_start < rel_end {
            cell_links.push(markdown::LinkSpan {
                range: start.saturating_add(rel_start)..start.saturating_add(rel_end),
                href: Arc::clone(&link.href),
            });
        }
    }
    cell_rows.extend(wrap(line, wrap_width, entry_id, start));
}

/// Word wrapping retains byte ranges into the original logical line. Discarded wrap spaces
/// remain in that source, so selecting across rows reproduces prose rather than screen lines.
fn wrap(line: &Line<'_>, width: u16, entry: u64, offset: usize) -> Vec<Arc<Row>> {
    let glyphs: Vec<_> = line.styled_graphemes(line.style).collect();
    let mut rows = Vec::new();
    let mut start = 0;
    let mut start_byte = offset;
    while start < glyphs.len() {
        let mut end = start;
        let mut used = 0;
        let mut boundary = None;
        while let Some(glyph) = glyphs.get(end) {
            let size = Span::raw(glyph.symbol).width();
            if used + size > usize::from(width) && end > start {
                break;
            }
            if glyph.is_whitespace() && end > start {
                boundary = Some(end);
            }
            used += size;
            end += 1;
        }
        if glyphs.get(end).is_some_and(|glyph| !glyph.is_whitespace())
            && let Some(at) = boundary
        {
            end = at;
        }
        end = end.max(start + 1);
        let mut result = Line::default().style(line.style);
        result.alignment = line.alignment;
        let mut hits = Vec::with_capacity(end.saturating_sub(start));
        let mut column: u16 = 0;
        let mut byte = start_byte;
        for glyph in glyphs.get(start..end).unwrap_or_default() {
            let next_byte = byte.saturating_add(glyph.symbol.len());
            let glyph_width = u16::try_from(Span::raw(glyph.symbol).width()).unwrap_or(2);
            column = column.saturating_add(glyph_width);
            hits.push((column, byte..next_byte));
            if let Some(last) = result.spans.last_mut()
                && last.style == glyph.style
            {
                last.content.to_mut().push_str(glyph.symbol);
            } else {
                result.push_span(Span::styled(glyph.symbol.to_owned(), glyph.style));
            }
            byte = next_byte;
        }
        let end_byte = byte;
        rows.push(Arc::new(Row {
            entry,
            range: start_byte..end_byte,
            line: result,
            hits,
            kind: RowKind::Text,
        }));
        start = end;
        start_byte = end_byte;
        while let Some(glyph) = glyphs.get(start).filter(|glyph| glyph.is_whitespace()) {
            start_byte = start_byte.saturating_add(glyph.symbol.len());
            start += 1;
        }
    }
    if rows.is_empty() {
        let mut empty = Line::default().style(line.style);
        empty.alignment = line.alignment;
        rows.push(Arc::new(Row {
            entry,
            range: offset..offset,
            line: empty,
            hits: Vec::new(),
            kind: RowKind::Text,
        }));
    }
    rows
}

const fn is_selectable_row(row: &Row) -> bool {
    row.entry != 0 && !row.hits.is_empty()
}

fn toggle(set: &mut BTreeSet<u64>, id: u64) {
    if !set.remove(&id) {
        set.insert(id);
    }
}

/// Inputs for a single `Reader::render_since` pass.
pub(super) struct TranscriptPass<'a> {
    pub(super) entries: &'a VecDeque<TranscriptEntry>,
    pub(super) tail: Vec<Line<'static>>,
    pub(super) animated: bool,
    pub(super) min_serial: u64,
}

#[derive(Default)]
pub(super) struct Reader {
    cells: Vec<Arc<Cell>>,
    cell_index: HashMap<u64, usize>,
    cache: HashMap<u64, Arc<Cell>>,
    streams: HashMap<u64, StreamLayout>,
    expanded: BTreeSet<u64>,
    listed_calls: BTreeSet<u64>,
    selection: Option<Selection>,
    drag_origin: Option<(Anchor, Anchor)>,
    pressed_link: Option<Arc<str>>,
    rows: Vec<Arc<Row>>,
    area: Rect,
    scroll: usize,
    anchor: Option<ScrollAnchor>,
    focused: Option<u64>,
    status: Option<String>,
}

impl Reader {
    #[cfg(test)]
    pub(super) fn invalidate_layouts(&mut self) {
        self.cache.clear();
        self.streams.clear();
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn clear_selection(&mut self) -> bool {
        self.drag_origin = None;
        self.pressed_link = None;
        let had_selection = self.selection.take().is_some();
        if had_selection {
            self.status = None;
        }
        had_selection
    }

    pub(super) fn clear_status(&mut self) -> bool {
        self.status.take().is_some()
    }

    pub(super) fn has_selection(&self) -> bool {
        self.selection.as_ref().is_some_and(|s| s.start != s.end)
    }

    /// Shift arrows extend a keyboard selection from the first visible text or current endpoint.
    /// The composer retains ordinary arrows and editing shortcuts.
    pub(super) fn selection_key(&mut self, key: KeyEvent, viewport: &mut Viewport) -> bool {
        if key.modifiers != KeyModifiers::SHIFT
            || !matches!(
                key.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
            )
        {
            return false;
        }
        if self.selection.is_none() {
            let Some(row) = self
                .rows
                .iter()
                .skip(self.scroll)
                .find(|row| is_selectable_row(row))
            else {
                return false;
            };
            let at = Anchor {
                entry: row.entry,
                offset: row.range.start,
            };
            self.selection = Some(Selection {
                cells: self.cells.iter().map(Arc::clone).collect(),
                start: at,
                end: at,
                dragging: false,
            });
        }
        let Some(current_end) = self.selection.as_ref().map(|selection| selection.end) else {
            return false;
        };
        let next = match key.code {
            KeyCode::Left => self.step_anchor_horizontal(current_end, false),
            KeyCode::Right => self.step_anchor_horizontal(current_end, true),
            KeyCode::Up => self.step_anchor_vertical(current_end, true),
            KeyCode::Down => self.step_anchor_vertical(current_end, false),
            _ => current_end,
        };
        if let Some(selection) = &mut self.selection {
            selection.end = next;
        }
        if let Some(row) = self.anchor_row(next)
            && (row < self.scroll
                || row >= self.scroll.saturating_add(usize::from(self.area.height)))
        {
            viewport.scroll = row;
        }
        true
    }

    fn anchor_row(&self, anchor: Anchor) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| {
                is_selectable_row(row)
                    && row.entry == anchor.entry
                    && row.range.contains(&anchor.offset)
            })
            .or_else(|| {
                self.rows.iter().rposition(|row| {
                    is_selectable_row(row)
                        && row.entry == anchor.entry
                        && row.range.end == anchor.offset
                })
            })
    }

    fn step_anchor_horizontal(&self, current: Anchor, forward: bool) -> Anchor {
        let Some(row_index) = self.anchor_row(current) else {
            return current;
        };
        let Some(row) = self.rows.get(row_index) else {
            return current;
        };
        if forward {
            if current.offset < row.range.end {
                let next_offset = row
                    .hits
                    .iter()
                    .find(|(_, range)| range.start > current.offset)
                    .map_or(row.range.end, |(_, range)| range.start);
                return Anchor {
                    entry: row.entry,
                    offset: next_offset,
                };
            }
            let Some(next_row) = self
                .rows
                .iter()
                .skip(row_index + 1)
                .find(|candidate| is_selectable_row(candidate))
            else {
                return current;
            };
            let offset =
                if next_row.entry == current.entry && next_row.range.start == current.offset {
                    next_row
                        .hits
                        .get(1)
                        .map_or(next_row.range.end, |(_, range)| range.start)
                } else {
                    next_row.range.start
                };
            return Anchor {
                entry: next_row.entry,
                offset,
            };
        }
        if current.offset > row.range.start {
            let prev_offset = row
                .hits
                .iter()
                .rev()
                .find(|(_, range)| range.start < current.offset)
                .map_or(row.range.start, |(_, range)| range.start);
            return Anchor {
                entry: row.entry,
                offset: prev_offset,
            };
        }
        let Some(prev_row) = self
            .rows
            .iter()
            .take(row_index)
            .rfind(|candidate| is_selectable_row(candidate))
        else {
            return current;
        };
        let offset = if prev_row.entry == current.entry && prev_row.range.end == current.offset {
            prev_row
                .hits
                .last()
                .map_or(prev_row.range.start, |(_, range)| range.start)
        } else {
            prev_row.range.end
        };
        Anchor {
            entry: prev_row.entry,
            offset,
        }
    }

    fn step_anchor_vertical(&self, current: Anchor, up: bool) -> Anchor {
        let row_index = self.anchor_row(current).unwrap_or(self.scroll);
        let mut selectable = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| is_selectable_row(row));
        let target = if up {
            selectable.rfind(|(index, _)| *index < row_index)
        } else {
            selectable.find(|(index, _)| *index > row_index)
        };
        target
            .and_then(|(_, row)| {
                row.hits.first().map(|(_, range)| Anchor {
                    entry: row.entry,
                    offset: range.start,
                })
            })
            .unwrap_or(current)
    }

    pub(super) fn status(&mut self, message: String) {
        self.status = Some(message);
    }

    #[cfg(test)]
    pub(super) fn status_text(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn cell(&self, id: u64) -> Option<&Arc<Cell>> {
        self.cell_index
            .get(&id)
            .and_then(|&index| self.cells.get(index))
    }

    pub(super) fn copy(&self) -> Option<String> {
        if let Some(selection) = &self.selection {
            let (start, end) = selection.ordered_bounds()?;
            if start == end {
                return None;
            }
            let mut parts = Vec::new();
            for (index, cell) in selection
                .cells
                .iter()
                .enumerate()
                .take(end.0 + 1)
                .skip(start.0)
            {
                if cell.is_foldable() && !self.expanded.contains(&cell.id) {
                    continue;
                }
                let from = if index == start.0 { start.1 } else { 0 };
                let to = if index == end.0 {
                    end.1
                } else {
                    cell.text.len()
                };
                // Whole-entry copying preserves Markdown tables even when displayed as records.
                parts.push(if from == 0 && to == cell.text.len() {
                    cell.payload()
                } else {
                    cell.text.get(from..to)?.to_owned()
                });
            }
            return Some(parts.join("\n\n"));
        }
        self.focused
            .and_then(|id| self.cell(id))
            .or_else(|| {
                self.cells
                    .iter()
                    .rev()
                    .find(|c| !c.tool && c.tone == TranscriptTone::Assistant)
            })
            .map(|c| c.payload())
    }

    pub(super) fn toggle_latest(&mut self) {
        let target = self
            .focused
            .filter(|&id| self.cell(id).is_some_and(|cell| cell.is_foldable()))
            .or_else(|| {
                self.cells
                    .iter()
                    .rev()
                    .find(|c| c.is_foldable())
                    .map(|c| c.id)
            });
        if let Some(id) = target {
            self.clear_selection();
            toggle(&mut self.expanded, id);
        }
    }

    fn toggle_disclosure(&mut self, disclosure: Disclosure) {
        self.clear_selection();
        match disclosure {
            Disclosure::Group(id) => {
                if let Some(run) = transcript_runs(&self.cells)
                    .find(|run| run.first().is_some_and(|cell| cell.id == id))
                {
                    if self.run_open(run) {
                        for cell in run {
                            self.listed_calls.remove(&cell.id);
                            self.expanded.remove(&cell.id);
                        }
                    } else {
                        self.listed_calls.extend(run.iter().map(|cell| cell.id));
                    }
                }
            }
            Disclosure::Entry(id) => {
                self.focused = Some(id);
                toggle(&mut self.expanded, id);
            }
        }
    }

    fn at(&self, column: u16, row: u16, end: bool) -> Option<Anchor> {
        let y = row
            .saturating_sub(self.area.y)
            .min(self.area.height.saturating_sub(1));
        let row = self.rows.get(self.scroll.saturating_add(usize::from(y)))?;
        if matches!(row.kind, RowKind::Disclosure(_)) {
            return None;
        }
        let columns = CellColumns::new(self.cell(row.entry)?.tone, self.area.width);
        let x = column.saturating_sub(self.area.x);
        let offset = match x.checked_sub(columns.inset + columns.marker) {
            None => row.range.start,
            Some(x) => {
                let hit = row.hits.iter().find(|(right, _)| x < *right);
                // Padded rows end at a byte boundary; flush rows keep their last-glyph target.
                hit.or_else(|| row.hits.last().filter(|_| columns.inset == 0))
                    .map_or(
                        row.range.end,
                        |(_, range)| if end { range.end } else { range.start },
                    )
            }
        };
        Some(Anchor {
            entry: row.entry,
            offset,
        })
    }

    fn extend_drag(&mut self, column: u16, row: u16) {
        let Some((origin_start, origin_end)) = self.drag_origin else {
            return;
        };
        let (Some(start), Some(end)) = (self.at(column, row, false), self.at(column, row, true))
        else {
            return;
        };
        let Some(selection) = &mut self.selection else {
            return;
        };
        let (Some(origin), Some(target)) =
            (selection.position(origin_start), selection.position(start))
        else {
            return;
        };
        if target < origin {
            selection.start = origin_end;
            selection.end = start;
        } else {
            selection.start = origin_start;
            selection.end = end;
        }
    }

    fn link_at(&self, column: u16, row: u16) -> Option<Arc<str>> {
        if !self.area.contains((column, row).into()) {
            return None;
        }
        let y = usize::from(row.saturating_sub(self.area.y));
        let row_item = self.rows.get(self.scroll.saturating_add(y))?;
        if row_item.kind != RowKind::Text || row_item.entry == 0 {
            return None;
        }
        let cell = self.cell(row_item.entry)?;
        if cell.links.is_empty() {
            return None;
        }
        let columns = CellColumns::new(cell.tone, self.area.width);
        let x = column
            .saturating_sub(self.area.x)
            .checked_sub(columns.inset + columns.marker)?;
        let (_, range) = row_item.hits.iter().find(|(right, _)| x < *right)?;
        cell.links
            .iter()
            .find(|link| link.range.contains(&range.start))
            .map(|link| Arc::clone(&link.href))
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent, viewport: &mut Viewport) -> Option<UiAction> {
        if !self.area.contains((mouse.column, mouse.row).into())
            && !self.selection.as_ref().is_some_and(|s| s.dragging)
        {
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed_link = None;
                let y = usize::from(mouse.row.saturating_sub(self.area.y));
                if let Some(row) = self.rows.get(self.scroll.saturating_add(y)) {
                    if let RowKind::Disclosure(disclosure) = row.kind {
                        self.toggle_disclosure(disclosure);
                        return Some(UiAction::None);
                    }
                    if row.entry != 0 {
                        self.focused = Some(row.entry);
                    }
                }
                self.pressed_link = self.link_at(mouse.column, mouse.row);
                let at = self.at(mouse.column, mouse.row, false)?;
                self.drag_origin = Some((at, self.at(mouse.column, mouse.row, true)?));
                self.selection = Some(Selection {
                    cells: self.cells.iter().map(Arc::clone).collect(),
                    start: at,
                    end: at,
                    dragging: true,
                });
                self.status = None;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if mouse.row < self.area.y {
                    viewport.scroll_up(1);
                }
                if mouse.row >= self.area.bottom() {
                    viewport.scroll_down(1);
                }
                self.extend_drag(mouse.column, mouse.row);
                if self.has_selection() {
                    self.pressed_link = None;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed_link = self.pressed_link.take();
                if self.has_selection() {
                    self.extend_drag(mouse.column, mouse.row);
                }
                if let Some(selection) = &mut self.selection {
                    selection.dragging = false;
                }
                self.drag_origin = None;
                if self.selection.as_ref().is_some_and(|s| s.start == s.end) {
                    self.selection = None;
                    if let Some(href) = pressed_link
                        && self.link_at(mouse.column, mouse.row).as_deref() == Some(href.as_ref())
                    {
                        return Some(UiAction::OpenLink(href));
                    }
                }
                return Some(
                    self.copy_selection()
                        .map_or(UiAction::None, UiAction::CopyTranscript),
                );
            }
            _ => return None,
        }
        Some(UiAction::None)
    }

    fn copy_selection(&self) -> Option<String> {
        self.selection.as_ref()?;
        self.copy()
    }

    #[cfg(test)]
    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        entries: &VecDeque<TranscriptEntry>,
        viewport: &mut Viewport,
        tail: Vec<Line<'static>>,
        animated: bool,
    ) {
        self.render_since(
            frame,
            area,
            viewport,
            TranscriptPass {
                entries,
                tail,
                animated,
                min_serial: 0,
            },
        );
    }

    pub(super) fn render_since(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        viewport: &mut Viewport,
        pass: TranscriptPass<'_>,
    ) {
        if area.is_empty() {
            self.area = area;
            return;
        }
        let following = viewport.scroll == usize::MAX;
        let anchor = self.capture_anchor(viewport, following);
        self.anchor = anchor;
        self.area = area;
        self.sync_cells(pass.entries, area.width, pass.min_serial);
        self.build_rows(pass.tail);
        self.restore_scroll(viewport, area.height, following, anchor);
        self.paint_rows(frame, area, pass.animated);
        self.paint_latest_badge(frame, area, viewport);
    }

    fn capture_anchor(&self, viewport: &Viewport, following: bool) -> Option<ScrollAnchor> {
        if following {
            return None;
        }
        if viewport.effective_scroll() == self.scroll && self.anchor.is_some() {
            return self.anchor;
        }
        self.rows
            .iter()
            .skip(viewport.effective_scroll())
            .find(|row| row.entry != 0)
            .map(|row| ScrollAnchor::from_row(row))
    }

    /// Measures the rendered row count of one transcript entry at `width`, reusing the incremental
    /// cell and markdown stream caches so inline viewport sizing stays O(1) on unchanged frames.
    pub(super) fn entry_row_count(&mut self, entry: &TranscriptEntry, width: u16) -> u16 {
        let cell = self.resolve_cell(entry, width.max(1));
        let expanded = self.expanded.contains(&entry.serial);
        let foldable = cell.is_foldable();
        let rows = if foldable && !expanded {
            1
        } else {
            cell.rows.len().saturating_add(usize::from(foldable))
        };
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    fn resolve_cell(&mut self, entry: &TranscriptEntry, width: u16) -> Arc<Cell> {
        let previous = self.cache.get(&entry.serial);
        let expanded = self.expanded.contains(&entry.serial);
        if let Some(cell) = previous
            && (cell.body_ready || !expanded)
            && cell.matches(entry, width)
        {
            return Arc::clone(cell);
        }
        let cell = Arc::new(Cell::build(
            entry,
            width,
            expanded,
            previous.map(Arc::as_ref),
            &mut self.streams,
        ));
        self.cache.insert(entry.serial, Arc::clone(&cell));
        cell
    }

    fn sync_cells(&mut self, entries: &VecDeque<TranscriptEntry>, width: u16, min_serial: u64) {
        if let Some(selection) = &self.selection {
            self.cells = selection.cells.iter().map(Arc::clone).collect();
        } else {
            let mut active = HashSet::with_capacity(entries.len());
            let cells: Vec<_> = entries
                .iter()
                .filter(|entry| entry.serial > min_serial)
                .map(|entry| {
                    active.insert(entry.serial);
                    self.resolve_cell(entry, width)
                })
                .collect();
            self.cache.retain(|id, _| active.contains(id));
            self.streams.retain(|id, _| active.contains(id));
            self.expanded.retain(|id| active.contains(id));
            self.listed_calls.retain(|id| active.contains(id));
            self.cells = cells;
        }
        self.cell_index.clear();
        self.cell_index.reserve(self.cells.len());
        for (index, cell) in self.cells.iter().enumerate() {
            self.cell_index.insert(cell.id, index);
        }
    }

    fn run_open(&self, run: &[Arc<Cell>]) -> bool {
        run.iter()
            .any(|cell| self.listed_calls.contains(&cell.id) || self.expanded.contains(&cell.id))
    }

    fn build_rows(&mut self, tail: Vec<Line<'static>>) {
        self.rows.clear();
        let last_id = self.cells.last().map(|cell| cell.id);
        for run in transcript_runs(&self.cells) {
            if let [first, ..] = run
                && first.is_foldable()
            {
                let open = if run.len() == 1 {
                    self.expanded.contains(&first.id)
                } else {
                    self.run_open(run)
                };
                if run.len() == 1 && open {
                    first.append_rows(&mut self.rows, self.area, true);
                    continue;
                }
                if run.len() == 1 && first.is_clock() {
                    if !self.rows.is_empty() {
                        self.rows.push(Arc::new(blank()));
                    }
                    self.rows.push(first.call_heading(self.area.width));
                    continue;
                }
                let active_thinking = run.last().is_some_and(|cell| {
                    cell.is_reasoning() && cell.pending && last_id == Some(cell.id)
                });
                let latest = run
                    .iter()
                    .rev()
                    .find(|cell| cell.tool && cell.pending)
                    .or_else(|| run.last())
                    .map_or_default(|cell| {
                        cell.activity_label(
                            cell.is_reasoning() && cell.pending && last_id == Some(cell.id),
                        )
                    });
                let disclosure = if run.len() == 1 {
                    Disclosure::Entry(first.id)
                } else {
                    Disclosure::Group(first.id)
                };
                self.rows.push(group_heading(
                    run,
                    disclosure,
                    latest.as_ref(),
                    open,
                    active_thinking,
                ));
                if !open {
                    continue;
                }
            }
            for cell in run {
                cell.append_rows(&mut self.rows, self.area, self.expanded.contains(&cell.id));
            }
        }
        for line in tail {
            self.rows.extend(wrap(&line, self.area.width.max(1), 0, 0));
        }
    }

    fn restore_scroll(
        &mut self,
        viewport: &mut Viewport,
        height: u16,
        following: bool,
        anchor: Option<ScrollAnchor>,
    ) {
        let total_rows = self
            .rows
            .len()
            .saturating_add(usize::from(self.status.is_some()));
        viewport.update(total_rows, usize::from(height));
        if !following
            && let Some(anchor) = anchor
            && let Some(row) = self.rows.iter().position(|row| anchor.matches(row))
        {
            viewport.scroll = row;
        }
        self.scroll = viewport.effective_scroll();
    }

    fn paint_rows(&self, frame: &mut Frame<'_>, area: Rect, animated: bool) {
        let selection_bounds = self
            .selection
            .as_ref()
            .and_then(Selection::ordered_bounds)
            .filter(|(start, end)| start != end);
        for y in 0..usize::from(area.height) {
            let row_index = self.scroll.saturating_add(y);
            let target = Rect::new(
                area.x,
                area.y.saturating_add(u16::try_from(y).unwrap_or(0)),
                area.width,
                1,
            );
            if let Some(row) = self.rows.get(row_index) {
                self.paint_row(frame, target, row, selection_bounds, animated);
            } else if row_index == self.rows.len()
                && let Some(status) = &self.status
            {
                frame.render_widget(
                    Paragraph::new(Line::styled(status.as_str(), current().style(Role::Muted))),
                    target,
                );
            } else {
                break;
            }
        }
    }

    fn paint_row(
        &self,
        frame: &mut Frame<'_>,
        target: Rect,
        row: &Row,
        selection_bounds: Option<((usize, usize), (usize, usize))>,
        animated: bool,
    ) {
        let cell_index = self.cell_index.get(&row.entry).copied();
        let mut spans = Vec::with_capacity(row.line.spans.len().saturating_add(3));
        let cell = cell_index.and_then(|index| self.cells.get(index));
        let columns = cell.map(|cell| CellColumns::new(cell.tone, target.width));
        if row.kind == RowKind::Text
            && let Some(cell) = cell
            && columns.as_ref().is_some_and(|columns| columns.marker != 0)
        {
            spans.push(if row.range.start == 0 {
                // A reasoning item can remain streaming on the wire after the answer begins.
                let active = cell.tool || self.cells.last().is_some_and(|last| last.id == cell.id);
                cell.marker(animated && active && self.selection.is_none())
            } else {
                Span::raw("  ")
            });
        }
        let highlight = (row.kind == RowKind::Text)
            .then_some(selection_bounds)
            .flatten()
            .and_then(|(start, end)| {
                let idx = cell_index?;
                if idx < start.0 || idx > end.0 {
                    return None;
                }
                let sel_from = if idx == start.0 { start.1 } else { 0 };
                let sel_to = if idx == end.0 { end.1 } else { usize::MAX };
                let from = sel_from.max(row.range.start);
                let to = sel_to.min(row.range.end);
                (from < to).then_some(from..to)
            });
        if let Some(sel) = highlight {
            push_highlighted_spans(&mut spans, &row.line.spans, row.range.start, sel);
        } else {
            spans.extend(
                row.line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style)),
            );
        }
        let mut line = Line::from(spans).style(row.line.style);
        line.alignment = row.line.alignment;
        let paragraph = Paragraph::new(line);
        let paragraph = if cell.is_some_and(|cell| cell.tone == TranscriptTone::User) {
            paragraph
                .style(current().style(Role::UserMessage))
                .block(Block::new().padding(Padding::horizontal(columns.map_or(0, |c| c.inset))))
        } else {
            paragraph
        };
        frame.render_widget(paragraph, target);
    }

    fn paint_latest_badge(&self, frame: &mut Frame<'_>, area: Rect, viewport: &Viewport) {
        if viewport.scroll == usize::MAX || area.height == 0 || self.scroll >= viewport.max_scroll()
        {
            return;
        }
        let label = " ↓ latest · Ctrl+End ";
        let width = u16::try_from(Span::raw(label).width())
            .unwrap_or(0)
            .min(area.width);
        frame.render_widget(
            Paragraph::new(label).style(current().chip(Role::Accent)),
            Rect::new(
                area.right().saturating_sub(width),
                area.bottom().saturating_sub(1),
                width,
                1,
            ),
        );
    }
}

/// Renders one finalized transcript entry into wrapped, styled terminal lines suitable for
/// committing into the host terminal's native scrollback buffer in inline mode.
pub(super) fn render_entry_for_scrollback(
    entry: &TranscriptEntry,
    width: u16,
    leading_blank: bool,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut streams = HashMap::new();
    let cell = Cell::build(entry, width, false, None, &mut streams);
    let mut raw_rows = Vec::new();
    cell.append_rows(&mut raw_rows, Rect::new(0, 0, width, 1), false);
    let tone = cell.tone;
    let foldable = cell.is_foldable();
    let first_marker = cell.marker(false);
    // Drop `cell` before unwrapping `raw_rows` so each `Arc<Row>` has a unique owner and its
    // `Line<'static>` spans move directly into the scrollback buffer without re-allocating.
    drop(cell);

    let columns = CellColumns::new(tone, width);
    let mut lines = Vec::with_capacity(raw_rows.len().saturating_add(usize::from(leading_blank)));
    if leading_blank && !foldable {
        lines.push(Line::default());
    }
    let mut marker = Some(first_marker);
    for row in raw_rows {
        let (kind, range_start, line_style, row_spans) = match Arc::try_unwrap(row) {
            Ok(owned) => (
                owned.kind,
                owned.range.start,
                owned.line.style,
                owned.line.spans,
            ),
            Err(shared) => (
                shared.kind,
                shared.range.start,
                shared.line.style,
                shared
                    .line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref().to_owned(), span.style))
                    .collect(),
            ),
        };
        let mut spans = Vec::with_capacity(row_spans.len().saturating_add(1));
        if kind == RowKind::Text && columns.marker != 0 {
            spans.push(if range_start == 0 {
                marker.take().unwrap_or_else(|| Span::raw("  "))
            } else {
                Span::raw("  ")
            });
        }
        spans.extend(row_spans);
        let base = if tone == TranscriptTone::User && kind == RowKind::Text {
            current().style(Role::UserMessage)
        } else {
            line_style
        };
        lines.push(Line::from(spans).style(base));
    }
    lines
}

fn append_cell_rows(rows: &mut Vec<Arc<Row>>, cell: &Cell, width: u16) {
    if cell.width == width {
        rows.extend(cell.rows.iter().map(Arc::clone));
        return;
    }
    // Rewrap pinned text rather than reading a newer canonical revision.
    let mut offset = 0_usize;
    let body_width = CellColumns::new(cell.tone, width).body;
    for text in cell.text.split('\n') {
        rows.extend(wrap(&Line::from(text), body_width, cell.id, offset));
        offset = offset.saturating_add(text.len()).saturating_add(1);
    }
}

fn transcript_runs(cells: &[Arc<Cell>]) -> impl Iterator<Item = &[Arc<Cell>]> {
    cells.chunk_by(|a, b| a.is_groupable() && b.is_groupable())
}

fn first_reasoning_line(text: &str) -> String {
    let mut visible = text.lines().filter_map(|line| {
        let line = line.trim();
        (!line.is_empty() && !line.starts_with("<!--")).then(|| line.trim_start_matches('#').trim())
    });
    let Some(first) = visible.next() else {
        return String::new();
    };
    let plain = first.replace("**", "");
    let mut summary: String = plain.chars().take(160).collect();
    if (plain.chars().count() > 160 || visible.next().is_some()) && !summary.ends_with('…') {
        summary.push('…');
    }
    summary
}

fn disclosure_row(disclosure: Disclosure, line: Line<'static>) -> Arc<Row> {
    Arc::new(Row {
        entry: disclosure.entry(),
        line,
        kind: RowKind::Disclosure(disclosure),
        ..blank()
    })
}

fn padding_row(entry: u64, offset: usize) -> Arc<Row> {
    Arc::new(Row {
        entry,
        range: offset..offset,
        kind: RowKind::Padding,
        ..blank()
    })
}

fn group_heading(
    run: &[Arc<Cell>],
    disclosure: Disclosure,
    latest: &str,
    open: bool,
    thinking: bool,
) -> Arc<Row> {
    let theme = current();
    let (thoughts, tools, failures, warnings, pending_tools) = run.iter().fold(
        (0_usize, 0_usize, 0_usize, 0_usize, 0_usize),
        |(thoughts, tools, err, warn, active), cell| {
            (
                thoughts + usize::from(cell.is_reasoning()),
                tools + usize::from(cell.tool),
                err + usize::from(cell.tool && cell.tone == TranscriptTone::Error),
                warn + usize::from(cell.tool && cell.tone == TranscriptTone::Warning),
                active + usize::from(cell.tool && cell.pending),
            )
        },
    );
    let arrow = if open { "▾ " } else { "▸ " };
    let count = |n, one, many| format!("{n} {}", if n == 1 { one } else { many });
    let count_label = match (thoughts, tools) {
        (0, n) => count(n, "tool call", "tool calls"),
        (n, 0) => count(n, "thought", "thoughts"),
        (m, n) => format!(
            "{} · {}",
            count(m, "thought", "thoughts"),
            count(n, "tool call", "tool calls"),
        ),
    };
    let mut spans = vec![
        Span::styled(arrow, theme.style(Role::AccentStrong)),
        Span::styled(count_label, theme.style(Role::Info)),
    ];
    if failures > 0 {
        spans.push(Span::styled(
            format!(" · {failures} failed"),
            theme.style(Role::Error),
        ));
    }
    if warnings > 0 {
        spans.push(Span::styled(
            format!(" · {}", count(warnings, "warning", "warnings")),
            theme.style(Role::Warning),
        ));
    }
    if pending_tools > 0 {
        spans.push(Span::styled(
            format!(" · {pending_tools} running"),
            theme.style(Role::Warm),
        ));
    } else if thinking {
        spans.push(Span::styled(" · thinking", theme.style(Role::ThinkingSand)));
    }
    if !latest.is_empty() {
        spans.push(Span::styled(
            format!(" · {latest}"),
            theme.style(Role::Neutral),
        ));
    }
    disclosure_row(disclosure, Line::from(spans))
}

fn push_highlighted_spans<'a>(
    out: &mut Vec<Span<'a>>,
    spans: &'a [Span<'static>],
    row_start: usize,
    selected: Range<usize>,
) {
    let mut byte = row_start;
    for span in spans {
        let text = span.content.as_ref();
        let span_end = byte.saturating_add(text.len());
        let overlap_start = selected.start.max(byte);
        let overlap_end = selected.end.min(span_end);
        if overlap_start >= overlap_end {
            out.push(Span::styled(text, span.style));
        } else {
            let rel_start = text.floor_char_boundary(overlap_start.saturating_sub(byte));
            let rel_end = text.ceil_char_boundary(overlap_end.saturating_sub(byte));
            if let Some(before) = text.get(..rel_start).filter(|s| !s.is_empty()) {
                out.push(Span::styled(before, span.style));
            }
            if let Some(middle) = text.get(rel_start..rel_end).filter(|s| !s.is_empty()) {
                out.push(Span::styled(
                    middle,
                    span.style.add_modifier(Modifier::REVERSED),
                ));
            }
            if let Some(after) = text.get(rel_end..).filter(|s| !s.is_empty()) {
                out.push(Span::styled(after, span.style));
            }
        }
        byte = span_end;
    }
}

fn blank() -> Row {
    Row {
        entry: 0,
        range: 0..0,
        line: Line::default(),
        hits: Vec::new(),
        kind: RowKind::Text,
    }
}

#[cfg(test)]
mod tests;
