//! Centralized visual design tokens, palette roles, and shared UI chrome for `mobius-cli`.
//!
//! Every screen (chat, Tasks Centre, Resume, pickers, Bots, Extensions, Setup, Gateway, Dashboard)
//! pulls its colors, surface elevation, selection bars, segmented pills, hairline rules, borders,
//! glyphs, spacing, and keybinding legends from this module.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, HighlightSpacing, List, ListItem, Paragraph};
use two_face::theme::EmbeddedThemeName;

// ---------------------------------------------------------------------------
// Spacing & Layout Tokens
// ---------------------------------------------------------------------------

/// Inset in terminal cells for user messages and the composer's horizontal padding.
pub(crate) const MESSAGE_INSET: u16 = 1;
/// Standard maximum width for compact full-screen form flows (Setup, Gateway, Cloudflare).
pub(crate) const PAGE_WIDTH_COMPACT: u16 = 82;
/// Standard maximum width for split/catalog full-screen views (Bots, Extensions).
pub(crate) const PAGE_WIDTH_WIDE: u16 = 92;
/// Minimum terminal width to render Tasks Centre side-by-side with the active chat.
pub(crate) const SIDEBAR_MIN_SPLIT_WIDTH: u16 = 78;
/// Bounds for the Tasks Centre split sidebar width.
pub(crate) const SIDEBAR_MIN_WIDTH: u16 = 30;
pub(crate) const SIDEBAR_MAX_WIDTH: u16 = 38;
/// Minimum width to split the Resume picker with its live preview pane.
pub(crate) const PREVIEW_MIN_SPLIT_WIDTH: u16 = 74;
/// Default centered popup geometry (percentage of terminal width × height).
pub(crate) const POPUP_WIDTH_PCT: u16 = 86;
pub(crate) const POPUP_HEIGHT_PCT: u16 = 70;
/// Larger centered popup geometry for transcript and command previews.
pub(crate) const PREVIEW_POPUP_WIDTH_PCT: u16 = 92;
pub(crate) const PREVIEW_POPUP_HEIGHT_PCT: u16 = 88;

// ---------------------------------------------------------------------------
// Glyph & Border Tokens
// ---------------------------------------------------------------------------

/// The miniature thinkingsand half-moon in two braille cells, for single-line headings.
pub(crate) const LOGO_LINE: &str = "⢕⡷";
/// Selection marker glyphs.
pub(crate) const CHEVRON: &str = "›";
pub(crate) const CHEVRON_PREFIX: &str = "› ";
/// Text input cursor glyphs.
pub(crate) const CURSOR_BLOCK: &str = "█";
pub(crate) const CURSOR_CARET: &str = "▏";
/// Hairline rule glyphs for horizontal and vertical dividers.
pub(crate) const RULE_H: &str = "─";
pub(crate) const RULE_V: &str = "│";
/// Session / device / task status glyphs.
pub(crate) const STATUS_ACTIVE: &str = "●";
pub(crate) const STATUS_CURRENT: &str = "◉";
pub(crate) const STATUS_IDLE: &str = "○";
pub(crate) const STATUS_PINNED: &str = "★";

/// Compact dotted braille rim: top/bottom dots sit away from the inner row for subtle
/// vertical breathing room without spending extra blank rows above and below content.
pub(crate) const DOTTED_BORDER: border::Set<'static> = border::Set {
    top_left: "⢰",
    top_right: "⡆",
    bottom_left: "⠸",
    bottom_right: "⠇",
    vertical_left: "⢸",
    vertical_right: "⡇",
    horizontal_top: "⠂",
    horizontal_bottom: "⠄",
};

// ---------------------------------------------------------------------------
// Semantic Color Roles & Theme
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Canvas,
    Text,
    UserMessage,
    Muted,
    Border,
    Accent,
    AccentStrong,
    Info,
    BackgroundCommand,
    Warm,
    Reasoning,
    ThinkingSand,
    Code,
    Neutral,
    Success,
    Warning,
    Error,
    Selection,
}

#[derive(Debug)]
pub(crate) struct Theme {
    pub(super) syntax_theme: EmbeddedThemeName,
    surface: Color,
    row_stripe: Color,
    chip_text: Color,
    foreground: Color,
    muted: Color,
    border: Color,
    accent: Color,
    accent_strong: Color,
    info: Color,
    warm: Color,
    reasoning: Color,
    thinking_sand: Color,
    code: Color,
    neutral: Color,
    success: Color,
    warning: Color,
    error: Color,
}

const NORD: Theme = Theme {
    syntax_theme: EmbeddedThemeName::Nord,
    surface: Color::Rgb(59, 66, 82),
    row_stripe: Color::Rgb(46, 52, 64),
    chip_text: Color::Rgb(30, 34, 42),
    foreground: Color::Rgb(216, 222, 233),
    muted: Color::Rgb(118, 131, 154),
    border: Color::Rgb(67, 76, 94),
    accent: Color::Rgb(136, 192, 208),
    accent_strong: Color::Rgb(143, 188, 187),
    info: Color::Rgb(129, 161, 193),
    warm: Color::Rgb(208, 135, 112),
    reasoning: Color::Rgb(180, 142, 173),
    thinking_sand: Color::Rgb(214, 184, 116),
    code: Color::Rgb(163, 190, 140),
    neutral: Color::Rgb(94, 129, 172),
    success: Color::Rgb(163, 190, 140),
    warning: Color::Rgb(235, 203, 139),
    error: Color::Rgb(191, 97, 106),
};

/// Ordered Nord palette used to give adjacent session rows distinct, scannable tints.
const SESSION_PALETTE: [Role; 7] = [
    Role::Accent,
    Role::Info,
    Role::Reasoning,
    Role::Code,
    Role::ThinkingSand,
    Role::Warm,
    Role::Text,
];

pub(crate) const fn current() -> &'static Theme {
    &NORD
}

impl Theme {
    pub(crate) const fn color(&self, role: Role) -> Color {
        match role {
            Role::Canvas | Role::Text | Role::UserMessage => self.foreground,
            Role::Muted => self.muted,
            Role::Border => self.border,
            Role::Accent => self.accent,
            Role::AccentStrong => self.accent_strong,
            Role::Info | Role::BackgroundCommand | Role::Selection => self.info,
            Role::Warm => self.warm,
            Role::Reasoning => self.reasoning,
            Role::ThinkingSand => self.thinking_sand,
            Role::Code => self.code,
            Role::Neutral => self.neutral,
            Role::Success => self.success,
            Role::Warning => self.warning,
            Role::Error => self.error,
        }
    }

    pub(crate) const fn style(&self, role: Role) -> Style {
        match role {
            Role::UserMessage => Style::new().fg(self.foreground).bg(self.surface),
            Role::Selection => self.selection_bar(),
            _ => Style::new().fg(self.color(role)),
        }
    }

    /// Primary section or screen heading: bold foreground text.
    pub(crate) const fn heading(&self) -> Style {
        Style::new()
            .fg(self.foreground)
            .add_modifier(Modifier::BOLD)
    }

    /// Secondary or accent heading (panel titles, card headings).
    pub(crate) const fn subheading(&self) -> Style {
        Style::new()
            .fg(self.accent_strong)
            .add_modifier(Modifier::BOLD)
    }

    /// Key cap inside a footer keybinding legend.
    pub(crate) const fn key_hint(&self) -> Style {
        self.heading()
    }

    /// Panel or divider border style, elevated to Frost blue when focused.
    pub(crate) const fn border(&self, focused: bool) -> Style {
        Style::new().fg(if focused { self.info } else { self.border })
    }

    /// A small filled label, such as a mode or a card's kind: dark text on the role's colour.
    pub(crate) const fn chip(&self, role: Role) -> Style {
        Style::new()
            .fg(self.chip_text)
            .bg(self.color(role))
            .add_modifier(Modifier::BOLD)
    }

    /// A subtle alternating row surface for compact session and option tables.
    pub(crate) const fn row_stripe(&self) -> Style {
        Style::new().bg(self.row_stripe)
    }

    /// Canonical full-width selection highlight bar (dark text on Frost blue).
    pub(crate) const fn selection_bar(&self) -> Style {
        Style::new()
            .fg(self.chip_text)
            .bg(self.info)
            .add_modifier(Modifier::BOLD)
    }

    /// Secondary text (timestamps, descriptions, subtitles) inside a selection highlight bar.
    pub(crate) const fn selection_bar_muted(&self) -> Style {
        Style::new()
            .fg(self.chip_text)
            .bg(self.info)
            .remove_modifier(Modifier::BOLD)
    }

    /// Subtle highlight bar for an unfocused list pane so only the focused pane glows Frost blue.
    pub(crate) const fn selection_bar_unfocused(&self) -> Style {
        Style::new().fg(self.foreground).bg(self.surface)
    }

    /// A segmented filter, status, or sort pill in pickers and sidebars.
    pub(crate) const fn pill(&self, active: bool, focused: bool) -> Style {
        if active && focused {
            self.chip(Role::Info)
        } else if active {
            Style::new()
                .fg(self.foreground)
                .bg(self.surface)
                .add_modifier(Modifier::BOLD)
        } else {
            self.style(Role::Muted)
        }
    }
}

/// Deterministic Nord tint for a session title so dense session lists are effortless to scan.
pub(crate) fn session_tint(key: &str) -> Role {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |acc, byte| {
        (acc ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let index = usize::try_from(hash % (SESSION_PALETTE.len() as u64)).unwrap_or(0);
    SESSION_PALETTE.get(index).copied().unwrap_or(Role::Text)
}

// ---------------------------------------------------------------------------
// Shared UI Chrome Builders
// ---------------------------------------------------------------------------

/// The "moon MÖBIUS section" line that heads full-screen management views.
pub(super) fn brand_header(section: &str) -> Line<'static> {
    let theme = current();
    Line::from(vec![
        Span::styled(format!("{LOGO_LINE} "), theme.style(Role::ThinkingSand)),
        Span::styled(
            "MÖBIUS",
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {section}"), theme.style(Role::Muted)),
    ])
}

/// A moon-prefixed screen or popup title ("⢕⡷ Resume a previous session").
pub(super) fn page_title(title: &str) -> Line<'static> {
    let theme = current();
    Line::from(vec![
        Span::styled(format!("{LOGO_LINE} "), theme.style(Role::ThinkingSand)),
        Span::styled(title.to_owned(), theme.heading()),
    ])
}

/// A hairline horizontal divider spanning `width` columns.
pub(super) fn rule_line(width: u16) -> Line<'static> {
    Line::styled(
        RULE_H.repeat(usize::from(width)),
        current().style(Role::Border),
    )
}

/// A hairline horizontal divider with an optional left status notice and right-aligned
/// `pos / total · pct% ─` counter, matching the Resume picker chrome.
pub(super) fn rule_with_counter(
    width: u16,
    notice: Option<(&str, Role)>,
    selected: usize,
    total: usize,
) -> Line<'static> {
    let theme = current();
    let position = if total == 0 { 0 } else { selected + 1 };
    let percent = if total <= 1 {
        0
    } else {
        (selected * 100) / (total - 1)
    };
    let counter = format!(" {position} / {total} · {percent}% ");
    let total_width = usize::from(width);
    let left_notice = notice.map(|(text, role)| {
        (
            format!(
                "{} ",
                super::terminal::truncate_width(text, total_width / 2)
            ),
            role,
        )
    });
    let notice_width = left_notice
        .as_ref()
        .map_or(0, |(text, _)| Line::from(text.as_str()).width());
    let rule_width = total_width
        .saturating_sub(notice_width)
        .saturating_sub(Line::from(counter.as_str()).width())
        .saturating_sub(1);
    let mut spans = Vec::new();
    if let Some((text, role)) = left_notice {
        spans.push(Span::styled(text, theme.style(role)));
    }
    spans.push(Span::styled(
        RULE_H.repeat(rule_width),
        theme.style(Role::Border),
    ));
    spans.push(Span::styled(counter, theme.style(Role::Muted)));
    spans.push(Span::styled(RULE_H, theme.style(Role::Border)));
    Line::from(spans)
}

/// Draws a hairline vertical `│` split-pane divider into `area`.
pub(super) fn render_vertical_rule(frame: &mut Frame<'_>, area: Rect) {
    let theme = current();
    let lines: Vec<Line<'static>> = (0..area.height)
        .map(|_| Line::styled(RULE_V, theme.style(Role::Border)))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Pads `spans` with trailing spaces in `fill` style so row stripes and highlight bars reach `width`.
pub(super) fn pad_line(spans: &mut Vec<Span<'static>>, width: usize, fill: Style) {
    let used: usize = spans.iter().map(Span::width).sum();
    let pad = width.saturating_sub(used);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), fill));
    }
}

/// A footer keybinding legend (`enter open   esc back   ↑/↓ move`) with bold key caps
/// and muted action labels.
pub(super) fn key_legend(items: &[(&str, &str)]) -> Line<'static> {
    key_legend_with("", "   ", items)
}

/// A compact footer keybinding legend with two-space gaps (for narrow sidebars and panels).
pub(super) fn key_legend_compact(items: &[(&str, &str)]) -> Line<'static> {
    key_legend_with("", "  ", items)
}

/// An indented footer keybinding legend for centered page layouts (Setup, Gateway, Cloudflare).
pub(super) fn key_legend_indented(items: &[(&str, &str)]) -> Line<'static> {
    key_legend_with("  ", "  ", items)
}

fn key_legend_with(prefix: &str, gap: &str, items: &[(&str, &str)]) -> Line<'static> {
    let theme = current();
    let mut spans = Vec::with_capacity(items.len() * 2 + 1);
    if !prefix.is_empty() {
        spans.push(Span::raw(prefix.to_owned()));
    }
    for (index, &(key, label)) in items.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(gap.to_owned()));
        }
        spans.push(Span::styled(key.to_owned(), theme.key_hint()));
        spans.push(Span::styled(format!(" {label}"), theme.style(Role::Muted)));
    }
    Line::from(spans)
}

/// Canonical bordered panel for full-screen views and split panes.
pub(super) fn panel(title: impl Into<String>, focused: bool) -> Block<'static> {
    let theme = current();
    let title_style = if focused {
        theme.subheading()
    } else {
        theme.heading()
    };
    Block::default()
        .title(format!(" {} ", title.into()))
        .title_style(title_style)
        .borders(Borders::ALL)
        .border_style(theme.border(focused))
        .style(theme.style(Role::Canvas))
}

/// Returns [`panel`] when `area` fits at least one interior cell; otherwise drops the border so
/// the panel's content remains visible on tight viewports.
pub(super) fn adaptive_panel(
    title: impl Into<String>,
    focused: bool,
    area: Rect,
) -> Block<'static> {
    let framed = panel(title, focused);
    let inner = framed.inner(area);
    if inner.height >= 1 && inner.width >= 1 {
        framed
    } else {
        Block::default().style(current().style(Role::Canvas))
    }
}

/// A list whose selected row wears the canonical Frost highlight bar behind a "› " marker.
pub(super) fn selectable_list<'a>(
    items: impl IntoIterator<Item = impl Into<ListItem<'a>>>,
) -> List<'a> {
    selectable_list_focused(items, true)
}

/// A list that wears the Frost highlight bar when focused and a muted Nord surface bar otherwise.
pub(super) fn selectable_list_focused<'a>(
    items: impl IntoIterator<Item = impl Into<ListItem<'a>>>,
    focused: bool,
) -> List<'a> {
    let theme = current();
    List::new(items)
        .highlight_symbol(if focused { CHEVRON_PREFIX } else { "  " })
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_style(if focused {
            theme.selection_bar()
        } else {
            theme.selection_bar_unfocused()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_role_matches_selection_bar_and_pill_states_are_distinct() {
        let theme = current();
        assert_eq!(theme.style(Role::Selection), theme.selection_bar());
        assert_eq!(theme.selection_bar().bg, theme.selection_bar_muted().bg);
        assert_ne!(theme.selection_bar(), theme.selection_bar_muted());

        let focused = theme.pill(true, true);
        let active = theme.pill(true, false);
        let inactive = theme.pill(false, false);
        assert_eq!(focused, theme.chip(Role::Info));
        assert_ne!(focused, active);
        assert_ne!(active, inactive);
    }

    #[test]
    fn rule_with_counter_fits_width_and_formats_position() {
        let line = rule_with_counter(40, Some(("↓ more", Role::Info)), 1, 5);
        assert_eq!(line.width(), 40);
        let rendered: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(rendered.starts_with("↓ more "));
        assert!(rendered.ends_with(" 2 / 5 · 25% ─"));

        let empty = rule_with_counter(32, None, 0, 0);
        assert_eq!(empty.width(), 32);
        let empty_text: String = empty
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(empty_text.ends_with(" 0 / 0 · 0% ─"));
    }

    #[test]
    fn key_legends_preserve_exact_labels_and_key_hint_style() {
        let line = key_legend_indented(&[("enter", "apply"), ("←→", "adjust")]);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "  enter apply  ←→ adjust");
        assert_eq!(line.spans[1].style, current().key_hint());
        assert_eq!(line.spans[2].style, current().style(Role::Muted));
    }

    #[test]
    fn session_tint_is_deterministic() {
        let first = session_tint("session-alpha");
        assert_eq!(first, session_tint("session-alpha"));
        assert!(SESSION_PALETTE.contains(&first));
    }
}
