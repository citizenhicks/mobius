//! Document-owned scrolling and selection. Screen wrapping is presentation, never source text.
//! Selection pins the displayed revision, while the gateway continues updating canonical history.

use std::collections::{BTreeSet, HashMap, VecDeque};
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
use ratatui::widgets::Paragraph;

use super::{TranscriptEntry, TranscriptTone, Viewport, markdown, motion};
use crate::frontend::catalog::UiAction;
use crate::frontend::theme::{Role, current};
use mobius::protocol::{FrontendBlockFormat, FrontendBlockRole};

pub(super) fn next_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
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

struct Row {
    entry: u64,
    range: Range<usize>,
    line: Line<'static>,
    /// Display columns and logical byte ranges, including wide/combining graphemes.
    hits: Vec<(u16, Range<usize>)>,
    toggle: Vec<u64>,
}

struct Cell {
    id: u64,
    source: String,
    title: Option<String>,
    detail: Option<String>,
    format: FrontendBlockFormat,
    tone: TranscriptTone,
    pending: bool,
    tool: bool,
    width: u16,
    expanded: bool,
    text: String,
    rows: Vec<Arc<Row>>,
}

impl Cell {
    fn matches(&self, entry: &TranscriptEntry, width: u16, expanded: bool) -> bool {
        self.width == width
            && self.expanded == expanded
            && self.source == entry.text
            && self.title == entry.title
            && self.detail == entry.detail
            && self.format == entry.format
            && self.tone == entry.tone
            && self.pending == entry.pending
            && self.tool
                == matches!(
                    entry.role,
                    Some(FrontendBlockRole::Tool | FrontendBlockRole::WebSearch)
                )
    }

    fn new(entry: &TranscriptEntry, width: u16, expanded: bool) -> Self {
        let tool = matches!(
            entry.role,
            Some(FrontendBlockRole::Tool | FrontendBlockRole::WebSearch)
        );
        let base = current().style(match entry.tone {
            TranscriptTone::Reasoning => Role::Reasoning,
            TranscriptTone::Error => Role::Error,
            TranscriptTone::Warning => Role::Warning,
            _ => Role::Text,
        });
        let base = if entry.tone == TranscriptTone::User {
            base.add_modifier(Modifier::BOLD)
        } else {
            base
        };
        let mut logical = Vec::new();
        if let Some(title) = &entry.title {
            logical.push(Line::styled(
                title.as_str().to_owned(),
                base.add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(detail) = &entry.detail {
            logical.extend(
                detail
                    .split('\n')
                    .map(|s| Line::styled(s.to_owned(), current().style(Role::Code))),
            );
        }
        let source = if matches!(entry.tone, TranscriptTone::User) {
            entry.text.strip_prefix("› ").unwrap_or(&entry.text)
        } else {
            &entry.text
        };
        if !source.is_empty() {
            if entry.format == FrontendBlockFormat::UnifiedDiff {
                if !super::view::push_unified_diff(
                    &mut logical,
                    source,
                    usize::from(width.saturating_sub(2)),
                ) {
                    logical.extend(source.split('\n').map(|s| Line::styled(s.to_owned(), base)));
                }
            } else if !tool
                && matches!(
                    entry.tone,
                    TranscriptTone::Assistant | TranscriptTone::Reasoning
                )
            {
                logical.extend(markdown::logical(
                    source,
                    base,
                    usize::from(width.saturating_sub(2).max(1)),
                ));
            } else {
                logical.extend(source.split('\n').map(|s| Line::styled(s.to_owned(), base)));
            }
        }
        let mut cell = Self {
            id: entry.serial,
            source: entry.text.as_str().to_owned(),
            title: entry.title.as_deref().map(str::to_owned),
            detail: entry.detail.as_deref().map(str::to_owned),
            format: entry.format,
            tone: entry.tone,
            pending: entry.pending,
            tool,
            width,
            expanded,
            text: String::new(),
            rows: Vec::new(),
        };
        for (index, line) in logical.into_iter().enumerate() {
            // Code fences have a visual gutter; it is not part of the code being copied.
            let mut line = line;
            if line.spans.first().is_some_and(|s| s.content == "│ ") {
                line.spans.remove(0);
            }
            if index > 0 {
                cell.text.push('\n');
            }
            let start = cell.text.len();
            cell.text.push_str(&line.to_string());
            cell.rows
                .extend(wrap(line, width.saturating_sub(2).max(1), cell.id, start));
        }
        cell
    }

    fn row_limit(&self, full_height: usize) -> usize {
        if self.tool && !self.expanded {
            4
        } else {
            full_height
        }
    }

    fn marker(&self, animated: bool) -> String {
        if self.tool {
            if self.pending {
                format!("{} ", if animated { motion::spinner() } else { "◌" })
            } else if self.tone == TranscriptTone::Error {
                "✕ ".into()
            } else {
                "■ ".into()
            }
        } else if self.tone == TranscriptTone::User {
            "▍ ".into()
        } else if self.tone == TranscriptTone::Reasoning {
            "⠿ ".into()
        } else {
            "• ".into()
        }
    }

    fn payload(&self) -> String {
        let mut parts = Vec::new();
        if self.tool {
            if let Some(title) = &self.title {
                parts.push(title.as_str());
            }
            if let Some(detail) = &self.detail {
                parts.push(detail.as_str());
            }
        }
        parts.push(self.source.strip_prefix("› ").unwrap_or(&self.source));
        parts.join("\n")
    }
}

/// Word wrapping retains byte ranges into the original logical line. Discarded wrap spaces
/// remain in that source, so selecting across rows reproduces prose rather than screen lines.
#[allow(
    clippy::indexing_slicing,
    reason = "start/end bound glyphs; bytes has one extra boundary"
)]
fn wrap(line: Line<'static>, width: u16, entry: u64, offset: usize) -> Vec<Arc<Row>> {
    let glyphs: Vec<_> = line.styled_graphemes(line.style).collect();
    let mut bytes = vec![offset];
    for glyph in &glyphs {
        bytes.push(bytes.last().copied().unwrap_or(offset) + glyph.symbol.len());
    }
    let mut rows = Vec::new();
    let mut start = 0;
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
        if end < glyphs.len()
            && !glyphs[end].is_whitespace()
            && let Some(at) = boundary
        {
            end = at;
        }
        end = end.max(start + 1);
        let mut result = Line::default().style(line.style);
        let mut hits = Vec::new();
        let mut column = 2;
        for (index, glyph) in glyphs.iter().enumerate().take(end).skip(start) {
            hits.push((column, bytes[index]..bytes[index + 1]));
            column += u16::try_from(Span::raw(glyph.symbol).width()).unwrap_or(2);
            result.push_span(Span::styled(glyph.symbol.to_owned(), glyph.style));
        }
        rows.push(Arc::new(Row {
            entry,
            range: bytes[start]..bytes[end],
            line: result,
            hits,
            toggle: Vec::new(),
        }));
        start = end;
        while glyphs
            .get(start)
            .is_some_and(ratatui::text::StyledGrapheme::is_whitespace)
        {
            start += 1;
        }
    }
    if rows.is_empty() {
        rows.push(Arc::new(Row {
            entry,
            range: offset..offset,
            line,
            hits: Vec::new(),
            toggle: Vec::new(),
        }));
    }
    rows
}

#[derive(Default)]
pub(super) struct Reader {
    cells: Vec<Arc<Cell>>,
    cache: HashMap<u64, Arc<Cell>>,
    expanded: BTreeSet<u64>,
    selection: Option<Selection>,
    drag_origin: Option<(Anchor, Anchor)>,
    rows: Vec<Arc<Row>>,
    area: Rect,
    scroll: usize,
    anchor: Option<Anchor>,
    focused: Option<u64>,
    status: Option<String>,
}

impl Reader {
    #[cfg(test)]
    pub(super) fn invalidate_layouts(&mut self) {
        self.cache.clear();
    }
    pub(super) fn clear_selection(&mut self) -> bool {
        self.drag_origin = None;
        self.selection.take().is_some()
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
                .find(|r| r.entry != 0 && !r.hits.is_empty())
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
        let Some(selection) = &mut self.selection else {
            return false;
        };
        let mut positions: Vec<_> = self
            .rows
            .iter()
            .filter(|r| r.entry != 0 && !r.hits.is_empty())
            .flat_map(|r| {
                r.hits
                    .iter()
                    .map(|(_, range)| Anchor {
                        entry: r.entry,
                        offset: range.start,
                    })
                    .chain(std::iter::once(Anchor {
                        entry: r.entry,
                        offset: r.range.end,
                    }))
            })
            .collect();
        positions.dedup();
        if positions.is_empty() {
            return false;
        }
        let index = positions
            .iter()
            .position(|a| *a == selection.end)
            .unwrap_or(0);
        let next = match key.code {
            KeyCode::Left => index.saturating_sub(1),
            KeyCode::Right => (index + 1).min(positions.len() - 1),
            KeyCode::Up | KeyCode::Down => {
                let row = self
                    .rows
                    .iter()
                    .position(|r| {
                        r.entry == selection.end.entry && r.range.contains(&selection.end.offset)
                    })
                    .or_else(|| {
                        self.rows.iter().rposition(|r| {
                            r.entry == selection.end.entry && r.range.end == selection.end.offset
                        })
                    })
                    .unwrap_or(self.scroll);
                let mut targets = self
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.entry != 0 && !r.hits.is_empty() && r.toggle.is_empty());
                let target = if key.code == KeyCode::Up {
                    targets.rfind(|(index, _)| *index < row)
                } else {
                    targets.find(|(index, _)| *index > row)
                };
                target
                    .and_then(|(_, target)| {
                        target.hits.first().and_then(|(_, range)| {
                            positions
                                .iter()
                                .position(|a| a.entry == target.entry && a.offset == range.start)
                        })
                    })
                    .unwrap_or(index)
            }
            _ => index,
        };
        if let Some(position) = positions.get(next) {
            selection.end = *position;
        }
        if let Some(row) = self
            .rows
            .iter()
            .position(|r| r.entry == selection.end.entry && r.range.contains(&selection.end.offset))
            && (row < self.scroll || row >= self.scroll + usize::from(self.area.height))
        {
            viewport.scroll = row;
        }
        true
    }

    pub(super) fn status(&mut self, message: String) {
        self.status = Some(message);
    }

    pub(super) fn copy(&self) -> Option<String> {
        if let Some(selection) = &self.selection {
            let position = |anchor: Anchor| {
                selection
                    .cells
                    .iter()
                    .position(|c| c.id == anchor.entry)
                    .map(|i| (i, anchor.offset))
            };
            let a = position(selection.start)?;
            let b = position(selection.end)?;
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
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
        self.cells
            .iter()
            .rev()
            .find(|c| Some(c.id) == self.focused)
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
            .filter(|id| self.cells.iter().any(|cell| cell.id == *id && cell.tool))
            .or_else(|| self.cells.iter().rev().find(|c| c.tool).map(|c| c.id));
        if let Some(id) = target {
            self.toggle(&[id]);
        }
    }

    fn toggle(&mut self, ids: &[u64]) {
        self.selection = None;
        let expand = ids.iter().any(|id| !self.expanded.contains(id));
        for id in ids {
            if expand {
                self.expanded.insert(*id);
            } else {
                self.expanded.remove(id);
            }
        }
    }

    fn at(&self, column: u16, row: u16, end: bool) -> Option<Anchor> {
        let y = row
            .saturating_sub(self.area.y)
            .min(self.area.height.saturating_sub(1));
        let row = self.rows.get(self.scroll + usize::from(y))?;
        if row.entry == 0 || !row.toggle.is_empty() {
            return None;
        }
        let x = column.saturating_sub(self.area.x);
        let offset = row
            .hits
            .iter()
            .rev()
            .find(|(column, _)| *column <= x)
            .map_or(
                row.range.start,
                |(_, range)| if end { range.end } else { range.start },
            );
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
        let order = |anchor: Anchor| {
            selection
                .cells
                .iter()
                .position(|cell| cell.id == anchor.entry)
                .map(|index| (index, anchor.offset))
        };
        let (Some(origin), Some(target)) = (order(origin_start), order(start)) else {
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

    pub(super) fn mouse(&mut self, mouse: MouseEvent, viewport: &mut Viewport) -> Option<UiAction> {
        if !self.area.contains((mouse.column, mouse.row).into())
            && !self.selection.as_ref().is_some_and(|s| s.dragging)
        {
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let y = usize::from(mouse.row.saturating_sub(self.area.y));
                if let Some(row) = self.rows.get(self.scroll + y) {
                    if !row.toggle.is_empty() {
                        let ids = row.toggle.as_slice().to_vec();
                        self.toggle(&ids);
                        return Some(UiAction::None);
                    }
                    self.focused = Some(row.entry);
                }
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
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.has_selection() {
                    self.extend_drag(mouse.column, mouse.row);
                }
                if let Some(selection) = &mut self.selection {
                    selection.dragging = false;
                }
                self.drag_origin = None;
                if self.selection.as_ref().is_some_and(|s| s.start == s.end) {
                    self.selection = None;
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

    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        entries: &VecDeque<TranscriptEntry>,
        viewport: &mut Viewport,
        tail: Vec<Line<'static>>,
        animated: bool,
    ) {
        if area.is_empty() {
            self.area = area;
            return;
        }
        let following = viewport.scroll == usize::MAX;
        let anchor = if following {
            None
        } else if viewport.effective_scroll() == self.scroll && self.anchor.is_some() {
            self.anchor
        } else {
            self.rows
                .iter()
                .skip(viewport.effective_scroll())
                .find(|r| r.entry != 0)
                .map(|r| Anchor {
                    entry: r.entry,
                    offset: r.range.start,
                })
        };
        self.anchor = anchor;
        self.area = area;
        self.cells = if let Some(selection) = &self.selection {
            selection.cells.iter().map(Arc::clone).collect()
        } else {
            let cells: Vec<_> = entries
                .iter()
                .map(|entry| {
                    let expanded = self.expanded.contains(&entry.serial);
                    if let Some(cell) = self.cache.get(&entry.serial)
                        && cell.matches(entry, area.width, expanded)
                    {
                        return Arc::clone(cell);
                    }
                    let cell = Arc::new(Cell::new(entry, area.width, expanded));
                    self.cache.insert(entry.serial, Arc::clone(&cell));
                    cell
                })
                .collect();
            self.cache
                .retain(|id, _| entries.iter().any(|e| e.serial == *id));
            self.expanded.retain(|id| self.cache.contains_key(id));
            cells
        };
        self.rows.clear();
        let mut index = 0;
        while let Some(cell) = self.cells.get(index) {
            let group_end = if cell.tool {
                self.cells.iter().skip(index).take_while(|c| c.tool).count() + index
            } else {
                index + 1
            };
            if group_end - index > 1 {
                let ids: Vec<_> = self
                    .cells
                    .iter()
                    .take(group_end)
                    .skip(index)
                    .map(|c| c.id)
                    .collect();
                let failures = self
                    .cells
                    .iter()
                    .take(group_end)
                    .skip(index)
                    .filter(|c| c.tone == TranscriptTone::Error)
                    .count();
                self.rows.push(Arc::new(Row {
                    entry: 0,
                    range: 0..0,
                    hits: Vec::new(),
                    toggle: ids,
                    line: Line::styled(
                        format!(
                            "Tools · {} calls · {failures} failed · click to expand/collapse",
                            group_end - index
                        ),
                        current().style(Role::Muted),
                    ),
                }));
            }
            for cell in self.cells.iter().take(group_end).skip(index) {
                if !self.rows.is_empty() && !cell.tool {
                    self.rows.push(Arc::new(blank()));
                }
                let rewrapped;
                let rows = if cell.width == area.width {
                    &cell.rows
                } else {
                    // Rewrap pinned text rather than reading a newer canonical revision.
                    rewrapped = cell
                        .text
                        .split('\n')
                        .scan(0, |offset, text| {
                            let start = *offset;
                            *offset += text.len() + 1;
                            Some(wrap(
                                Line::from(text.to_owned()),
                                area.width.saturating_sub(2).max(1),
                                cell.id,
                                start,
                            ))
                        })
                        .flatten()
                        .collect::<Vec<_>>();
                    &rewrapped
                };
                let limit = cell.row_limit(rows.len());
                self.rows.extend(rows.iter().take(limit).map(Arc::clone));
                if cell.tool && rows.len() > 4 {
                    self.rows.push(Arc::new(Row {
                        entry: 0,
                        range: 0..0,
                        hits: Vec::new(),
                        toggle: vec![cell.id],
                        line: Line::styled(
                            if cell.expanded {
                                "  − Hide details".into()
                            } else {
                                format!("  + {} more rows · click or Alt+Enter", rows.len() - 4)
                            },
                            current().style(Role::Muted),
                        ),
                    }));
                }
            }
            index = group_end;
        }
        for line in tail {
            self.rows.extend(wrap(line, area.width.max(1), 0, 0));
        }
        if let Some(status) = &self.status {
            self.rows.push(Arc::new(Row {
                line: Line::styled(status.as_str().to_owned(), current().style(Role::Muted)),
                ..blank()
            }));
        }
        viewport.update(self.rows.len(), usize::from(area.height));
        if !following
            && let Some(anchor) = anchor
            && let Some(row) = self.rows.iter().position(|r| {
                r.entry == anchor.entry
                    && (r.range.contains(&anchor.offset) || r.range.start == anchor.offset)
            })
        {
            viewport.scroll = row;
        }
        self.scroll = viewport.effective_scroll();
        for (y, row) in self
            .rows
            .iter()
            .skip(self.scroll)
            .take(usize::from(area.height))
            .enumerate()
        {
            let mut line = Line::from(
                row.line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref().to_owned(), span.style))
                    .collect::<Vec<_>>(),
            )
            .style(row.line.style);
            line.alignment = row.line.alignment;
            if let Some(cell) = self.cells.iter().find(|c| c.id == row.entry) {
                line.spans.insert(
                    0,
                    Span::styled(
                        if row.range.start == 0 {
                            cell.marker(animated)
                        } else {
                            "  ".into()
                        },
                        current().style(Role::Accent),
                    ),
                );
            }
            if let Some(selection) = &self.selection {
                let order = |a: Anchor| {
                    selection
                        .cells
                        .iter()
                        .position(|c| c.id == a.entry)
                        .map(|i| (i, a.offset))
                };
                if let (Some(a), Some(b), Some(i)) = (
                    order(selection.start),
                    order(selection.end),
                    selection.cells.iter().position(|c| c.id == row.entry),
                ) {
                    let (start, end) = if a <= b { (a, b) } else { (b, a) };
                    // Every content span is one grapheme; the gutter is deliberately unselected.
                    for (span, (_, range)) in line.spans.iter_mut().skip(1).zip(&row.hits) {
                        if (i, range.end) > start && (i, range.start) < end {
                            span.style = span.style.add_modifier(Modifier::REVERSED);
                        }
                    }
                }
            }
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(
                    area.x,
                    area.y + u16::try_from(y).unwrap_or(0),
                    area.width,
                    1,
                ),
            );
        }
        if viewport.scroll != usize::MAX && area.height > 0 && self.scroll < viewport.max_scroll() {
            let label = " ↓ latest · Ctrl+End ";
            let width = u16::try_from(label.len()).unwrap_or(0).min(area.width);
            frame.render_widget(
                Paragraph::new(label).style(current().style(Role::Accent)),
                Rect::new(area.right() - width, area.bottom() - 1, width, 1),
            );
        }
    }
}

fn blank() -> Row {
    Row {
        entry: 0,
        range: 0..0,
        line: Line::default(),
        hits: Vec::new(),
        toggle: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
