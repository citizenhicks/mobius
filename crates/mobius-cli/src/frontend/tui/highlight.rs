use std::path::Path;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme};
use syntect::parsing::SyntaxSet;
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
    let syntax = syntaxes()
        .find_syntax_by_token(path)
        .or_else(|| syntaxes().find_syntax_by_extension(Path::new(path).extension()?.to_str()?))?;
    let mut highlighter = HighlightLines::new(syntax, theme());
    LinesWithEndings::from(code)
        .map(|line| {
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
        })
        .collect()
}
