use std::path::Path;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedLazyThemeSet;

use crate::frontend::theme::current;

const MAX_LINE_BYTES: usize = 4 * 1024;

fn syntaxes() -> &'static SyntaxSet {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

fn theme() -> &'static Theme {
    static THEMES: OnceLock<EmbeddedLazyThemeSet> = OnceLock::new();
    THEMES
        .get_or_init(two_face::theme::extra)
        .get(current().syntax_theme)
}

/// Preloads syntax definitions and the color theme off the UI thread so the first code block
/// renders without stalling frame draw.
pub(super) fn warm() {
    let _: &SyntaxSet = syntaxes();
    let _: &Theme = theme();
}

pub(super) fn lines(code: &str, path: &str) -> Option<Vec<Vec<Span<'static>>>> {
    if code.lines().any(|line| line.len() > MAX_LINE_BYTES) {
        return None;
    }
    let syntax = syntax_for(path)?;
    let mut highlighter = HighlightLines::new(syntax, theme());
    LinesWithEndings::from(code)
        .map(|line| highlight(&mut highlighter, line))
        .collect()
}

fn syntax_for(path: &str) -> Option<&'static SyntaxReference> {
    syntaxes()
        .find_syntax_by_token(path)
        .or_else(|| syntaxes().find_syntax_by_extension(Path::new(path).extension()?.to_str()?))
}

fn highlight(highlighter: &mut HighlightLines<'_>, line: &str) -> Option<Vec<Span<'static>>> {
    highlighter
        .highlight_line(line, syntaxes())
        .ok()
        .map(|ranges| {
            let mut spans = ranges
                .into_iter()
                .filter_map(|(style, text)| {
                    let text = text.trim_end_matches(['\n', '\r']);
                    (!text.is_empty()).then(|| {
                        let mut rendered = Style::default().fg(Color::Rgb(
                            style.foreground.r,
                            style.foreground.g,
                            style.foreground.b,
                        ));
                        if style.font_style.contains(FontStyle::BOLD) {
                            rendered = rendered.add_modifier(Modifier::BOLD);
                        }
                        Span::styled(text.to_owned(), rendered)
                    })
                })
                .collect::<Vec<_>>();
            if spans.is_empty() {
                spans.push(Span::raw(String::new()));
            }
            spans
        })
}

/// Only complete lines advance the saved parser. A partial line may still change token kind.
struct CodePrefix {
    owner: u64,
    theme: &'static Theme,
    path: String,
    code: String,
    highlighter: HighlightLines<'static>,
}

/// Incremental syntax-highlighting delta for a streaming fenced code block.
pub(super) struct StreamLines {
    /// True when `completed` continues the caller's previously rendered complete lines.
    pub(super) incremental: bool,
    pub(super) completed: Vec<Vec<Span<'static>>>,
    pub(super) partial: Option<Vec<Span<'static>>>,
}

fn preview_line(
    current_theme: &'static Theme,
    highlighter: HighlightLines<'static>,
    line: &str,
) -> (HighlightLines<'static>, Option<Vec<Span<'static>>>) {
    let (colors, parser) = highlighter.state();
    let saved_colors = colors.clone(); // rules-allow: syntect mutates state per line
    let saved_parser = parser.clone(); // rules-allow: syntect mutates state per line
    let restored = HighlightLines::from_state(current_theme, saved_colors, saved_parser);
    let spans = highlight(
        &mut HighlightLines::from_state(current_theme, colors, parser),
        line,
    );
    (restored, spans)
}

pub(super) fn streaming_lines(
    owner: u64,
    code: &str,
    path: &str,
    can_reuse: bool,
) -> Option<StreamLines> {
    // Oniguruma's capture regions are thread-bound. Keep just the last active fence.
    thread_local! {
        static PREFIX: std::cell::Cell<Option<Box<CodePrefix>>> = const { std::cell::Cell::new(None) };
    }
    let current_theme = theme();
    let (mut prefix, incremental) = match PREFIX.take() {
        Some(prefix)
            if can_reuse
                && prefix.owner == owner
                && std::ptr::eq(prefix.theme, current_theme)
                && prefix.path == path
                && code.starts_with(&prefix.code) =>
        {
            (prefix, true)
        }
        _ => {
            let syntax = syntax_for(path)?;
            (
                Box::new(CodePrefix {
                    owner,
                    theme: current_theme,
                    path: path.to_owned(),
                    code: String::new(),
                    highlighter: HighlightLines::new(syntax, current_theme),
                }),
                false,
            )
        }
    };
    let mut completed = Vec::new();
    let mut partial = None;
    for line in LinesWithEndings::from(code.get(prefix.code.len()..)?) {
        if line.trim_end_matches(['\n', '\r']).len() > MAX_LINE_BYTES {
            return None;
        }
        if line.ends_with('\n') {
            completed.push(highlight(&mut prefix.highlighter, line)?);
            prefix.code.push_str(line);
        } else {
            let (restored, spans) = preview_line(prefix.theme, prefix.highlighter, line);
            prefix.highlighter = restored;
            partial = Some(spans?);
        }
    }
    PREFIX.set(Some(prefix));
    Some(StreamLines {
        incremental,
        completed,
        partial,
    })
}
