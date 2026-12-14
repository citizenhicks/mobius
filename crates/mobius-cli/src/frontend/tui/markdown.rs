//! Small Markdown-to-ratatui renderer for assistant transcript messages.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pulldown_cmark::{
    Alignment, BrokenLink, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::frontend::theme::{Role, current};

/// Clickable link span located by UTF-8 byte range within its rendered logical line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LinkSpan {
    pub(super) range: Range<usize>,
    pub(super) href: Arc<str>,
}

/// One rendered Markdown line together with any clickable link spans it contains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RenderedLine {
    pub(super) line: Line<'static>,
    pub(super) links: Vec<LinkSpan>,
}

fn options() -> Options {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options
}

pub(in crate::frontend) fn render(source: &str, base: Style, width: usize) -> Vec<Line<'static>> {
    render_with_mode(source, base, width, true, None)
        .0
        .into_iter()
        .map(|rendered| rendered.line)
        .collect()
}

/// Logical lines for the reader: table layout uses the viewport width, prose soft wraps
/// are left to the reader, and clickable link spans retain byte offsets into each line.
pub(super) fn logical_with_links(source: &str, base: Style, width: usize) -> Vec<RenderedLine> {
    render_with_mode(source, base, width, false, None).0
}

#[cfg(test)]
pub(super) fn logical(source: &str, base: Style, width: usize) -> Vec<Line<'static>> {
    logical_with_links(source, base, width)
        .into_iter()
        .map(|rendered| rendered.line)
        .collect()
}

fn next_fence_owner() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy)]
struct FenceReuse {
    owner: u64,
    /// `Some(has_lines)` enables incremental highlighting; `has_lines` tells whether at least
    /// one complete code line is already rendered in `previous`.
    reuse_has_lines: Option<bool>,
}

struct FenceOutput {
    /// Start index in `Writer::lines` for the active fence's completed lines.
    start: usize,
    /// Exclusive end index in `Writer::lines` for the newly rendered completed lines.
    completed_end: usize,
    /// Total `Writer::lines` immediately after the fence (including any trailing partial line).
    end_after_partial: usize,
    incremental: bool,
    closed_by_following: bool,
}

fn render_with_mode(
    source: &str,
    base: Style,
    width: usize,
    soft_wrap: bool,
    stream_fence: Option<FenceReuse>,
) -> (Vec<RenderedLine>, Option<FenceOutput>) {
    let mut writer = Writer::new(base, width);
    writer.stream_fence = stream_fence;
    writer.soft_wrap = soft_wrap;
    for event in Parser::new_ext(source, options()) {
        writer.event(event);
    }
    writer.finish_with_fence()
}

/// Optional leading prefix applied to rendered markdown lines (`first` on line 0, `rest` after).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct LinePrefix {
    pub(super) first: &'static str,
    pub(super) rest: &'static str,
    pub(super) style: Style,
}

/// Caches finished top-level blocks directly inside the caller's line buffer while reparsing only
/// the unfinished stream tail.
#[derive(Default)]
pub(super) struct StreamCache {
    width: usize,
    base: Style,
    prefix: Option<LinePrefix>,
    soft_wrap: bool,
    source_bytes: usize,
    prefix_bytes: usize,
    prefix_lines: usize,
    prefix_has_unresolved_ref: bool,
    prefix_has_html: bool,
    fence_owner: u64,
    fence_range: Option<Range<usize>>,
}

impl StreamCache {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    fn fence_owner(&mut self) -> u64 {
        if self.fence_owner == 0 {
            self.fence_owner = next_fence_owner();
        }
        self.fence_owner
    }

    #[cfg(test)]
    pub(super) const fn prefix_bytes(&self) -> usize {
        self.prefix_bytes
    }

    /// Incrementally updates `target` for `source` and returns the index of the first modified line.
    pub(super) fn render_into(
        &mut self,
        source: &str,
        base: Style,
        width: usize,
        prefix: Option<LinePrefix>,
        target: &mut Vec<Line<'static>>,
    ) -> usize {
        self.render_into_mode(source, base, width, prefix, target, true)
    }

    /// Incrementally updates logical (unwrapped prose) lines and link spans for the reader,
    /// returning the index of the first modified line.
    pub(super) fn render_logical_links_into(
        &mut self,
        source: &str,
        base: Style,
        width: usize,
        target: &mut Vec<RenderedLine>,
    ) -> usize {
        self.render_into_mode(source, base, width, None, target, false)
    }

    #[cfg(test)]
    pub(super) fn render_logical_into(
        &mut self,
        source: &str,
        base: Style,
        width: usize,
        target: &mut Vec<Line<'static>>,
    ) -> usize {
        self.render_into_mode(source, base, width, None, target, false)
    }

    fn render_into_mode<S: From<RenderedLine> + PartialEq>(
        &mut self,
        source: &str,
        base: Style,
        width: usize,
        prefix: Option<LinePrefix>,
        target: &mut Vec<S>,
        soft_wrap: bool,
    ) -> usize {
        let changed_layout = self.width != width
            || self.base != base
            || self.prefix != prefix
            || self.soft_wrap != soft_wrap;
        if !changed_layout && self.source_bytes == source.len() && !target.is_empty() {
            return target.len();
        }
        let reset =
            changed_layout || source.len() < self.source_bytes || target.len() < self.prefix_lines;
        if reset {
            self.clear();
            self.width = width;
            self.base = base;
            self.prefix = prefix;
            self.soft_wrap = soft_wrap;
        }
        let tail = source.get(self.prefix_bytes..);
        let (tail_has_ref_defs, split) = tail.filter(|_| !reset).map_or((false, 0), inspect_tail);
        // Only a newly parsed CommonMark link reference definition or raw HTML can alter an
        // earlier finished block's inline links or block spacing.
        let invalidates_prefix = tail.is_none_or(|tail| {
            (self.prefix_has_unresolved_ref && tail_has_ref_defs)
                || (self.prefix_has_html && tail.contains('<'))
        });
        let keep = match tail.filter(|_| !reset && !invalidates_prefix) {
            None => {
                self.prefix_bytes = 0;
                self.prefix_lines = 0;
                self.prefix_has_unresolved_ref = false;
                self.prefix_has_html = false;
                self.fence_range = None;
                target.clear();
                let (rendered, fence) = render_with_mode(
                    source,
                    base,
                    width,
                    soft_wrap,
                    Some(FenceReuse {
                        owner: self.fence_owner(),
                        reuse_has_lines: None,
                    }),
                );
                let still_tail = fence.as_ref().is_some_and(|output| {
                    rendered.len() == output.end_after_partial && !output.closed_by_following
                });
                append_prefixed(target, rendered, prefix);
                if still_tail && let Some(output) = fence {
                    self.fence_range = Some(output.start..output.completed_end);
                }
                0
            }
            Some(tail) => {
                let keep = self.prefix_lines;
                let previous = target.split_off(keep);
                let (finished, remaining) = tail.split_at_checked(split).unwrap_or(("", tail));
                if !finished.is_empty() {
                    self.fence_range = None;
                    let (rendered, unresolved_ref, has_html) =
                        render_prefix_chunk(finished, base, width, soft_wrap);
                    append_prefixed(target, rendered, prefix);
                    self.prefix_bytes += finished.len();
                    self.prefix_lines = target.len();
                    self.prefix_has_unresolved_ref |= unresolved_ref;
                    self.prefix_has_html |= has_html;
                }
                let prev_fence = self.fence_range.take().filter(|range| {
                    finished.is_empty() && range.start >= keep && range.end <= keep + previous.len()
                });
                let owner = self.fence_owner();
                let (rendered, fence) = render_with_mode(
                    remaining,
                    base,
                    width,
                    soft_wrap,
                    Some(FenceReuse {
                        owner,
                        reuse_has_lines: prev_fence.as_ref().map(|range| !range.is_empty()),
                    }),
                );
                let still_tail = fence.as_ref().is_some_and(|output| {
                    rendered.len() == output.end_after_partial && !output.closed_by_following
                });
                if let (Some(prev_range), Some(output)) = (prev_fence, fence.as_ref())
                    && output.incremental
                {
                    let rel_start = prev_range.start - keep;
                    let rel_end = prev_range.end - keep;
                    let has_output = !rendered.is_empty() || rel_start < rel_end;
                    let mut before = Vec::with_capacity(rel_start);
                    if !target.is_empty() && has_output {
                        before.push(blank_prefixed(prefix).into());
                    }
                    let mut rendered_iter = rendered.into_iter();
                    for line in rendered_iter.by_ref().take(output.start) {
                        let is_first = target.is_empty() && before.is_empty();
                        before.push(apply_prefix(line, prefix, is_first).into());
                    }
                    if previous.get(..rel_start) == Some(before.as_slice()) {
                        let mut prev_iter = previous.into_iter();
                        target.extend(prev_iter.by_ref().take(rel_end));
                        let added_completed = output.completed_end.saturating_sub(output.start);
                        for line in rendered_iter.by_ref().take(added_completed) {
                            let is_first = target.is_empty();
                            target.push(apply_prefix(line, prefix, is_first).into());
                        }
                        let new_fence_end = target.len();
                        for line in rendered_iter {
                            let is_first = target.is_empty();
                            target.push(apply_prefix(line, prefix, is_first).into());
                        }
                        if still_tail {
                            self.fence_range = Some(prev_range.start..new_fence_end);
                        }
                        self.source_bytes = source.len();
                        return keep
                            + rel_end
                            + target
                                .iter()
                                .skip(keep + rel_end)
                                .zip(prev_iter)
                                .take_while(|(a, b)| *a == b)
                                .count();
                    }
                    let (full, _) = render_with_mode(remaining, base, width, soft_wrap, None);
                    append_prefixed(target, full, prefix);
                } else {
                    let before_append = target.len();
                    let had_blank = !target.is_empty() && !rendered.is_empty();
                    append_prefixed(target, rendered, prefix);
                    if still_tail && let Some(output) = fence {
                        let offset = before_append + usize::from(had_blank);
                        self.fence_range =
                            Some((offset + output.start)..(offset + output.completed_end));
                    }
                }
                // Container layout and reference resolution may change any tail line.
                keep + target
                    .iter()
                    .skip(keep)
                    .zip(&previous)
                    .take_while(|(a, b)| a == b)
                    .count()
            }
        };
        self.source_bytes = source.len();
        keep
    }
}

impl From<RenderedLine> for Line<'static> {
    fn from(rendered: RenderedLine) -> Self {
        rendered.line
    }
}

fn blank_prefixed(prefix: Option<LinePrefix>) -> RenderedLine {
    let mut blank = Line::default();
    if let Some(prefix) = prefix {
        blank
            .spans
            .insert(0, Span::styled(prefix.rest, prefix.style));
    }
    RenderedLine {
        line: blank,
        links: Vec::new(),
    }
}

fn apply_prefix(
    mut rendered: RenderedLine,
    prefix: Option<LinePrefix>,
    first: bool,
) -> RenderedLine {
    if let Some(prefix) = prefix {
        let marker = if first { prefix.first } else { prefix.rest };
        rendered
            .line
            .spans
            .insert(0, Span::styled(marker, prefix.style));
        let shift = marker.len();
        for link in &mut rendered.links {
            link.range.start = link.range.start.saturating_add(shift);
            link.range.end = link.range.end.saturating_add(shift);
        }
    }
    rendered
}

fn append_prefixed<S: From<RenderedLine> + PartialEq>(
    target: &mut Vec<S>,
    lines: Vec<RenderedLine>,
    prefix: Option<LinePrefix>,
) {
    if lines.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push(blank_prefixed(prefix).into());
    }
    for rendered in lines {
        let first = target.is_empty();
        target.push(apply_prefix(rendered, prefix, first).into());
    }
}

fn render_prefix_chunk(
    source: &str,
    base: Style,
    width: usize,
    soft_wrap: bool,
) -> (Vec<RenderedLine>, bool, bool) {
    let mut has_unresolved_ref = false;
    let mut has_html = false;
    let mut callback = |_: BrokenLink<'_>| {
        has_unresolved_ref = true;
        None
    };
    let mut writer = Writer::new(base, width);
    writer.soft_wrap = soft_wrap;
    for event in Parser::new_with_broken_link_callback(source, options(), Some(&mut callback)) {
        if matches!(event, Event::Html(_) | Event::InlineHtml(_)) {
            has_html = true;
        }
        writer.event(event);
    }
    (writer.finish(), has_unresolved_ref, has_html)
}

fn inspect_tail(source: &str) -> (bool, usize) {
    let parser = Parser::new_ext(source, options());
    if parser.reference_definitions().iter().next().is_some() {
        return (true, 0);
    }
    let mut depth = 0_usize;
    let mut cacheable = false;
    let mut finished = 0;
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    cacheable = matches!(
                        tag,
                        Tag::Paragraph
                            | Tag::Heading { .. }
                            | Tag::CodeBlock(CodeBlockKind::Fenced(_))
                    );
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && cacheable
                    && source
                        .get(range.end..)
                        .is_some_and(|rest| rest.starts_with('\n') || rest.starts_with("\r\n"))
                {
                    // Container blocks stay in the tail until a following top-level block closes.
                    finished = range.end;
                }
            }
            _ => {}
        }
    }
    (false, finished)
}

struct Item {
    first_prefix: String,
    continuation_width: usize,
    first_line: bool,
}

struct CellSpan {
    span: Span<'static>,
    link: Option<Arc<str>>,
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<(Vec<Vec<CellSpan>>, bool)>,
    row: Vec<Vec<CellSpan>>,
    cell: Vec<CellSpan>,
    in_head: bool,
}

struct ActiveLink {
    href: Arc<str>,
    clickable: bool,
    had_text: bool,
}

struct Writer {
    stream_fence: Option<FenceReuse>,
    fence_output: Option<FenceOutput>,
    soft_wrap: bool,
    base: Style,
    width: usize,
    lines: Vec<RenderedLine>,
    current: Option<Line<'static>>,
    current_bytes: usize,
    current_links: Vec<LinkSpan>,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    items: Vec<Item>,
    blockquote_depth: usize,
    in_code_block: bool,
    code_language: String,
    code_buffer: String,
    needs_blank: bool,
    active_link: Option<ActiveLink>,
    table: Option<Table>,
}

impl Writer {
    fn new(base: Style, width: usize) -> Self {
        Self {
            stream_fence: None,
            fence_output: None,
            soft_wrap: true,
            base,
            width: width.max(1),
            lines: Vec::new(),
            current: None,
            current_bytes: 0,
            current_links: Vec::new(),
            styles: vec![Style::default()],
            lists: Vec::new(),
            items: Vec::new(),
            blockquote_depth: 0,
            in_code_block: false,
            code_language: String::new(),
            code_buffer: String::new(),
            needs_blank: false,
            active_link: None,
            table: None,
        }
    }

    fn finish(self) -> Vec<RenderedLine> {
        self.finish_with_fence().0
    }

    fn finish_with_fence(mut self) -> (Vec<RenderedLine>, Option<FenceOutput>) {
        self.flush();
        while self
            .lines
            .last()
            .is_some_and(|rendered| rendered.line.spans.is_empty())
        {
            self.lines.pop();
        }
        (self.lines, self.fence_output)
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.text(&text);
            }
            Event::Code(code) => self.push_styled(&code, current().style(Role::Code)),
            Event::SoftBreak => self.push(" "),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.start_block();
                self.push_styled("———", current().style(Role::Border));
                self.flush();
                self.needs_blank = true;
            }
            Event::Html(html) | Event::InlineHtml(html) => self.text(&html),
            Event::TaskListMarker(checked) => self.push_styled(
                if checked { "[x] " } else { "[ ] " },
                current().style(if checked {
                    Role::Success
                } else {
                    Role::Neutral
                }),
            ),
            Event::FootnoteReference(_) => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.start_block(),
            Tag::Heading { level, .. } => {
                self.start_block();
                self.push_style(heading_style(level));
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.blockquote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.start_block();
                let language: String = match kind {
                    CodeBlockKind::Fenced(language) => language
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .into(),
                    CodeBlockKind::Indented => String::new(),
                };
                if !language.is_empty() {
                    self.push_styled(
                        &language,
                        current().style(Role::Warm).add_modifier(Modifier::ITALIC),
                    );
                    self.flush();
                }
                self.code_language = language;
                self.in_code_block = true;
            }
            Tag::List(start) => {
                self.start_block();
                self.lists.push(start);
            }
            Tag::Item => self.start_item(),
            Tag::Emphasis => {
                self.push_style(Style::default().add_modifier(Modifier::ITALIC));
            }
            Tag::Strong => {
                self.push_style(Style::default().add_modifier(Modifier::BOLD));
            }
            Tag::Strikethrough => {
                self.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT));
            }
            Tag::Link { dest_url, .. } => {
                let clickable = super::links::parse(&dest_url).is_some();
                self.active_link = Some(ActiveLink {
                    href: Arc::from(dest_url.as_ref()),
                    clickable,
                    had_text: false,
                });
                let style = if clickable {
                    current()
                        .style(Role::Info)
                        .add_modifier(Modifier::UNDERLINED)
                } else {
                    Style::default()
                };
                self.push_style(style);
            }
            Tag::Table(alignments) => {
                self.start_block();
                self.table = Some(Table {
                    alignments,
                    ..Table::default()
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                }
            }
            Tag::TableRow
            | Tag::TableCell
            | Tag::FootnoteDefinition(_)
            | Tag::Image { .. }
            | Tag::MetadataBlock(_)
            // ponytail: only emitted under parser options this renderer never enables.
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => {
                self.flush();
                self.needs_blank = true;
            }
            TagEnd::Heading(_) => {
                self.pop_style();
                self.flush();
                self.needs_blank = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                self.needs_blank = true;
            }
            TagEnd::CodeBlock => self.end_code_block(),
            TagEnd::List(_) => {
                self.lists.pop();
                self.needs_blank = true;
            }
            TagEnd::Item => {
                self.flush();
                self.items.pop();
                self.needs_blank = false;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                if let Some(active) = self.active_link.take()
                    && !active.had_text
                    && !active.href.is_empty()
                {
                    let style = if active.clickable {
                        current()
                            .style(Role::Info)
                            .add_modifier(Modifier::UNDERLINED)
                    } else {
                        Style::default()
                    };
                    let link = active.clickable.then_some(Arc::clone(&active.href));
                    self.push_styled_with_link(&active.href, style, link);
                }
            }
            TagEnd::Table => self.end_table(),
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push((row, true));
                    table.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push((row, table.in_head));
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.row.push(std::mem::take(&mut table.cell));
                }
            }
            TagEnd::FootnoteDefinition
            | TagEnd::Image
            | TagEnd::MetadataBlock(_)
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript => {}
        }
    }

    fn start_block(&mut self) {
        self.flush();
        if self.needs_blank && self.items.is_empty() && !self.lines.is_empty() {
            self.push_blank();
        }
        self.needs_blank = false;
    }

    fn start_item(&mut self) {
        self.flush();
        let depth = self.lists.len().max(1);
        let indent = " ".repeat((depth - 1) * 4);
        let marker = match self.lists.last_mut() {
            Some(Some(index)) => {
                let marker = format!("{index}. ");
                *index += 1;
                marker
            }
            Some(None) | None => "- ".into(),
        };
        self.items.push(Item {
            continuation_width: indent.len() + marker.len(),
            first_prefix: indent + &marker,
            first_line: true,
        });
        self.needs_blank = false;
    }

    fn text(&mut self, text: &str) {
        if self.in_code_block {
            self.code_buffer.push_str(text);
            return;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.flush();
            }
            if !part.is_empty() {
                self.push(part);
            }
        }
    }

    fn push(&mut self, text: &str) {
        self.push_styled(text, Style::default());
    }

    fn push_styled(&mut self, text: &str, style: Style) {
        let link = if let Some(active) = self.active_link.as_mut() {
            if !text.is_empty() {
                active.had_text = true;
            }
            active.clickable.then(|| Arc::clone(&active.href))
        } else {
            None
        };
        self.push_styled_with_link(text, style, link);
    }

    fn push_styled_with_link(&mut self, text: &str, style: Style, link: Option<Arc<str>>) {
        let style = self.styles.last().copied().unwrap_or_default().patch(style);
        if let Some(table) = self.table.as_mut() {
            table.cell.push(CellSpan {
                span: Span::styled(text.to_owned(), style),
                link,
            });
            return;
        }
        self.ensure_line();
        if let Some(line) = self.current.as_mut() {
            let start = self.current_bytes;
            line.push_span(Span::styled(text.to_owned(), style));
            self.current_bytes = self.current_bytes.saturating_add(text.len());
            if let Some(href) = link
                && self.current_bytes > start
            {
                push_link_span(&mut self.current_links, start..self.current_bytes, href);
            }
        }
    }

    fn ensure_line(&mut self) {
        if self.current.is_some() {
            return;
        }
        let theme = current();
        let style = if self.blockquote_depth > 0 {
            self.base
                .patch(theme.style(Role::Info).add_modifier(Modifier::ITALIC))
        } else {
            self.base
        };
        let mut line = Line::default().style(style);
        for _ in 0..self.blockquote_depth {
            line.push_span(Span::styled("> ", theme.style(Role::AccentStrong)));
        }
        if let Some(item) = self.items.last_mut() {
            if std::mem::take(&mut item.first_line) {
                line.push_span(Span::styled(
                    std::mem::take(&mut item.first_prefix),
                    theme.style(Role::Warm),
                ));
            } else {
                line.push_span(Span::raw(" ".repeat(item.continuation_width)));
            }
        }
        if self.in_code_block {
            line.push_span(Span::styled("│ ", theme.style(Role::Neutral)));
        }
        self.current_bytes = line.spans.iter().map(|span| span.content.len()).sum();
        self.current_links.clear();
        self.current = Some(line);
    }

    fn flush(&mut self) {
        let links = std::mem::take(&mut self.current_links);
        self.current_bytes = 0;
        if let Some(line) = self.current.take()
            && !line.spans.is_empty()
        {
            let mut continuation = "> ".repeat(self.blockquote_depth);
            if let Some(item) = self.items.last() {
                continuation.extend(std::iter::repeat_n(' ', item.continuation_width));
            }
            if self.in_code_block {
                continuation.push_str("│ ");
            }
            if self.soft_wrap {
                self.lines.extend(
                    wrap_line(line, self.width, &continuation, self.in_code_block)
                        .into_iter()
                        .map(|line| RenderedLine {
                            line,
                            links: Vec::new(),
                        }),
                );
            } else {
                self.lines.push(RenderedLine { line, links });
            }
        }
    }

    fn push_blank(&mut self) {
        if self
            .lines
            .last()
            .is_none_or(|rendered| !rendered.line.spans.is_empty())
        {
            self.lines.push(RenderedLine {
                line: Line::default(),
                links: Vec::new(),
            });
        }
    }

    fn push_style(&mut self, style: Style) {
        let current = self.styles.last().copied().unwrap_or_default();
        self.styles.push(current.patch(style));
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn push_code_spans(&mut self, spans: Vec<Span<'static>>) {
        self.ensure_line();
        if let Some(line) = self.current.as_mut() {
            line.spans.extend(spans);
        }
        self.flush();
    }

    fn end_code_block(&mut self) {
        let code = std::mem::take(&mut self.code_buffer);
        if let Some(fence) = self.stream_fence.take()
            && let Some(streamed) = super::highlight::streaming_lines(
                fence.owner,
                &code,
                &self.code_language,
                fence.reuse_has_lines.is_some(),
            )
        {
            let start = self.lines.len();
            if streamed.incremental
                && fence.reuse_has_lines == Some(true)
                && let Some(item) = self.items.last_mut()
            {
                item.first_line = false;
            }
            for spans in streamed.completed {
                self.push_code_spans(spans);
            }
            let completed_end = self.lines.len();
            if let Some(spans) = streamed.partial {
                self.push_code_spans(spans);
            }
            self.fence_output = Some(FenceOutput {
                start,
                completed_end,
                end_after_partial: self.lines.len(),
                incremental: streamed.incremental,
                closed_by_following: false,
            });
            self.in_code_block = false;
            self.needs_blank = true;
            return;
        }
        if let Some(output) = self.fence_output.as_mut() {
            output.closed_by_following = true;
        }
        let lines = super::highlight::lines(&code, &self.code_language).unwrap_or_else(|| {
            code.lines()
                .map(|line| vec![Span::styled(line.to_owned(), current().style(Role::Code))])
                .collect()
        });
        for spans in lines {
            self.push_code_spans(spans);
        }
        self.in_code_block = false;
        self.needs_blank = true;
    }

    fn end_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let prefix_width =
            self.blockquote_depth * 2 + self.items.last().map_or(0, |item| item.continuation_width);
        let (widths, stacked) = allocate_table_widths(&table, self.width, prefix_width);
        if stacked && table.rows.len() > 1 {
            self.render_stacked_table(&table);
        } else {
            self.render_grid_table(table, &widths);
        }
        self.needs_blank = true;
    }

    fn render_stacked_table(&mut self, table: &Table) {
        let header_row = table.rows.first().map(|(row, _)| row.as_slice());
        for (row, header) in &table.rows {
            if *header {
                continue;
            }
            for (column, cell) in row.iter().enumerate() {
                if let Some(label) = header_row.and_then(|row| row.get(column)) {
                    let header_style = current()
                        .style(Role::AccentStrong)
                        .add_modifier(Modifier::BOLD);
                    for span in label {
                        self.push_styled_with_link(
                            &span.span.content,
                            span.span.style.patch(header_style),
                            span.link.as_ref().map(Arc::clone),
                        );
                    }
                    self.push(": ");
                }
                for span in cell {
                    self.push_styled_with_link(
                        &span.span.content,
                        span.span.style,
                        span.link.as_ref().map(Arc::clone),
                    );
                }
                self.flush();
            }
            self.push_blank();
        }
    }

    fn render_grid_table(&mut self, table: Table, widths: &[usize]) {
        for (row, header) in table.rows {
            let mut row_cells = row.into_iter();
            let cells: Vec<_> = widths
                .iter()
                .map(|width| {
                    let cell = row_cells.next().unwrap_or_default();
                    wrap_cell_spans(&cell, (*width).max(1))
                })
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for display_row in 0..height {
                self.render_table_row(&cells, widths, &table.alignments, display_row, header);
            }
            if header {
                self.push_styled(
                    &widths
                        .iter()
                        .map(|width| "─".repeat(*width))
                        .collect::<Vec<_>>()
                        .join("─┼─"),
                    current().style(Role::Neutral),
                );
                self.flush();
            }
        }
    }

    fn render_table_row(
        &mut self,
        cells: &[Vec<Vec<CellSpan>>],
        widths: &[usize],
        alignments: &[Alignment],
        display_row: usize,
        header: bool,
    ) {
        let theme = current();
        let header_style = theme.style(Role::AccentStrong).add_modifier(Modifier::BOLD);
        for (column, wrapped) in cells.iter().enumerate() {
            let cell = wrapped.get(display_row).map_or(&[][..], Vec::as_slice);
            if column > 0 {
                self.push_styled(" │ ", theme.style(Role::Neutral));
            }
            let padding = widths
                .get(column)
                .copied()
                .unwrap_or_default()
                .saturating_sub(cell.iter().map(|part| part.span.width()).sum());
            let left = match alignments.get(column) {
                Some(Alignment::Right) => padding,
                Some(Alignment::Center) => padding / 2,
                Some(Alignment::Left | Alignment::None) | None => 0,
            };
            self.push(&" ".repeat(left));
            for part in cell {
                let style = if header {
                    part.span.style.patch(header_style)
                } else {
                    part.span.style
                };
                self.push_styled_with_link(
                    &part.span.content,
                    style,
                    part.link.as_ref().map(Arc::clone),
                );
            }
            self.push(&" ".repeat(padding.saturating_sub(left)));
        }
        self.flush();
    }
}

fn push_link_span(links: &mut Vec<LinkSpan>, range: Range<usize>, href: Arc<str>) {
    if let Some(last) = links.last_mut()
        && last.range.end == range.start
        && Arc::ptr_eq(&last.href, &href)
    {
        last.range.end = range.end;
    } else {
        links.push(LinkSpan { range, href });
    }
}

fn wrap_cell_spans(cell: &[CellSpan], width: usize) -> Vec<Vec<CellSpan>> {
    let total_width: usize = cell.iter().map(|part| part.span.width()).sum();
    if total_width <= width {
        return vec![
            cell.iter()
                .map(|part| CellSpan {
                    span: Span::styled(part.span.content.as_ref().to_owned(), part.span.style),
                    link: part.link.as_ref().map(Arc::clone),
                })
                .collect(),
        ];
    }
    let mut glyphs: Vec<(&str, Style, Option<&Arc<str>>, bool)> = Vec::new();
    for part in cell {
        for glyph in part.span.styled_graphemes(Style::default()) {
            glyphs.push((
                glyph.symbol,
                glyph.style,
                part.link.as_ref(),
                glyph.is_whitespace(),
            ));
        }
    }
    let mut result = Vec::new();
    let mut start = 0;
    while start < glyphs.len() {
        let mut used = 0;
        let mut end = start;
        let mut word_break = None;
        while let Some(&(symbol, _, _, whitespace)) = glyphs.get(end) {
            let next = used + Span::raw(symbol).width();
            if next > width {
                break;
            }
            used = next;
            if whitespace && end > start {
                word_break = Some(end);
            }
            end += 1;
        }
        if glyphs.get(end).is_some_and(|&(_, _, _, ws)| !ws)
            && let Some(boundary) = word_break
        {
            end = boundary;
        }
        end = end.max(start + 1);
        let mut wrapped: Vec<CellSpan> = Vec::new();
        for &(symbol, style, link, _) in glyphs.get(start..end).unwrap_or_default() {
            if let Some(last) = wrapped.last_mut()
                && last.span.style == style
                && match (&last.link, link) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
            {
                last.span.content.to_mut().push_str(symbol);
            } else {
                wrapped.push(CellSpan {
                    span: Span::styled(symbol.to_owned(), style),
                    link: link.map(Arc::clone),
                });
            }
        }
        result.push(wrapped);
        start = end;
        while glyphs.get(start).is_some_and(|&(_, _, _, ws)| ws) {
            start += 1;
        }
    }
    if result.is_empty() {
        result.push(Vec::new());
    }
    result
}

fn allocate_table_widths(
    table: &Table,
    max_width: usize,
    prefix_width: usize,
) -> (Vec<usize>, bool) {
    let mut widths: Vec<usize> = (0..table.alignments.len())
        .map(|column| {
            table
                .rows
                .iter()
                .filter_map(|(row, _)| row.get(column))
                .map(|cell| cell.iter().map(|part| part.span.width()).sum())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let separators = widths.len().saturating_sub(1) * 3;
    let budget = max_width.saturating_sub(prefix_width + separators);
    // Preserve compact statuses/counts; paths and URLs surrender excess width before prose.
    let metrics: Vec<_> = widths
        .iter()
        .enumerate()
        .map(|(column, natural)| {
            let tokens = table
                .rows
                .iter()
                .filter_map(|(row, _)| row.get(column))
                .any(|spans| {
                    let text: String = spans.iter().map(|s| s.span.content.as_ref()).collect();
                    text.contains('/') || text.contains("://")
                });
            let compact = *natural <= 12;
            let minimum = if compact {
                *natural
            } else if tokens {
                10
            } else {
                14
            };
            (
                minimum.min(*natural),
                if compact {
                    0
                } else if tokens {
                    2
                } else {
                    1
                },
            )
        })
        .collect();
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let candidate = widths
            .iter_mut()
            .zip(&metrics)
            .filter(|(w, metric)| **w > metric.0)
            .max_by_key(|(w, metric)| (metric.1, **w - metric.0))
            .map(|(width, _)| width);
        let Some(column) = candidate else {
            break;
        };
        *column -= 1;
        total -= 1;
    }
    let stacked = total + separators + prefix_width > max_width;
    (widths, stacked)
}

fn wrap_line(
    line: Line<'static>,
    width: usize,
    continuation: &str,
    hard: bool,
) -> Vec<Line<'static>> {
    if line.width() <= width {
        return vec![line];
    }
    let graphemes: Vec<_> = line.styled_graphemes(line.style).collect();
    let continuation = if Span::raw(continuation).width() < width {
        continuation
    } else {
        ""
    };
    let mut result = Vec::new();
    let mut start = 0;
    while start < graphemes.len() {
        let prefix = if start == 0
            || Span::raw(continuation).width()
                + graphemes
                    .get(start)
                    .map_or(0, |grapheme| Span::raw(grapheme.symbol).width())
                > width
        {
            ""
        } else {
            continuation
        };
        let content_start = if start == 0 {
            continuation.chars().count()
        } else {
            start
        };
        let mut used = Span::raw(prefix).width();
        let mut end = start;
        let mut word_break = None;
        while let Some(grapheme) = graphemes.get(end) {
            let next = used + Span::raw(grapheme.symbol).width();
            if next > width {
                break;
            }
            used = next;
            if !hard && grapheme.is_whitespace() && end > content_start {
                word_break = Some(end);
            }
            end += 1;
        }
        if graphemes
            .get(end)
            .is_some_and(|grapheme| !grapheme.is_whitespace())
            && let Some(boundary) = word_break
        {
            end = boundary;
        }
        // A terminal narrower than one wide grapheme must still make progress.
        end = end.max(start + 1);
        let mut wrapped = Line::styled(prefix.to_owned(), line.style);
        for grapheme in graphemes.get(start..end).unwrap_or_default() {
            if let Some(last) = wrapped.spans.last_mut()
                && last.style == grapheme.style
            {
                last.content.to_mut().push_str(grapheme.symbol);
            } else {
                wrapped.push_span(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
            }
        }
        result.push(wrapped);
        start = end;
        if !hard {
            while graphemes
                .get(start)
                .is_some_and(ratatui::text::StyledGrapheme::is_whitespace)
            {
                start += 1;
            }
        }
    }
    result
}

const fn heading_style(level: HeadingLevel) -> Style {
    let theme = current();
    match level {
        HeadingLevel::H1 => theme
            .style(Role::Accent)
            .add_modifier(Modifier::BOLD)
            .add_modifier(Modifier::UNDERLINED),
        HeadingLevel::H2 => theme.style(Role::AccentStrong).add_modifier(Modifier::BOLD),
        HeadingLevel::H3 => theme.style(Role::Info).add_modifier(Modifier::BOLD),
        HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => {
            theme.style(Role::Info).add_modifier(Modifier::ITALIC)
        }
    }
}

#[cfg(test)]
mod tests;
