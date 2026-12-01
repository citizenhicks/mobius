//! Limn byte spans for Markdown fences, diff hunks, and the read-only source viewer.

use gpui::{App, Context, HighlightStyle, Hsla, SharedString, Window};
use gpui_base::TextViewDefaults;
use gpui_base::input::{
    EditorState, FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter,
    InputHighlighterFactory, Rope,
};
use gpui_component::Theme;
use gpui_component::diff::{DiffFile, DiffState};
use limn::{Grammar, Token, TokenKind};
use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

type Styles = Vec<(Range<usize>, HighlightStyle)>;

fn grammar(language: &str) -> Option<&'static Grammar> {
    let language = if language.eq_ignore_ascii_case("mdx")
        || language.eq_ignore_ascii_case("markdown-inline")
        || language.eq_ignore_ascii_case("markdown_inline")
    {
        "markdown"
    } else if language.eq_ignore_ascii_case("pyi") {
        "python"
    } else if language.eq_ignore_ascii_case("ktm") {
        "kotlin"
    } else {
        language
    };
    limn::lang::all()
        .lookup(language)
        .filter(|g| g.name() != "plain")
}

fn style(
    kind: TokenKind,
    theme: &dyn HighlightStyleResolver,
    danger: Option<Hsla>,
) -> Option<HighlightStyle> {
    let scope = match kind {
        TokenKind::Plain => return None,
        TokenKind::Keyword | TokenKind::Deleted => "keyword",
        TokenKind::Type => "type",
        TokenKind::Constant => "constant",
        TokenKind::Number => "number",
        TokenKind::String | TokenKind::Inserted => "string",
        TokenKind::Escape => "string.escape",
        TokenKind::Comment => "comment",
        TokenKind::Func => "function",
        TokenKind::Variable => "variable",
        TokenKind::Property => "property",
        TokenKind::Operator => "operator",
        TokenKind::Punctuation => "punctuation",
        TokenKind::Section => "title",
        TokenKind::Error => {
            return theme.style("error").or_else(|| {
                danger.map(|color| HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                })
            });
        }
    };
    theme.style(scope)
}

fn highlighter(cx: &App) -> impl Fn(&str, &str) -> Styles + Send + Sync + 'static {
    let theme = Arc::clone(&Theme::global(cx).highlight_theme);
    let danger = Theme::global(cx).danger;
    move |language, source| {
        let mut runs = Vec::new();
        if let Some(grammar) = grammar(language) {
            limn::each_token(source, Some(grammar), Some(limn::lang::all()), |token| {
                if let Some(style) = style(token.kind, theme.as_ref(), Some(danger)) {
                    runs.push((token.start as usize..token.end as usize, style));
                }
            });
        }
        runs
    }
}

pub(crate) fn install_markdown_highlighting(cx: &mut App) {
    fn install(cx: &mut App) {
        let highlight = highlighter(cx);
        TextViewDefaults::global(cx)
            .with_code_block_highlighter(move |block| {
                block
                    .lang()
                    .map_or_else(Vec::new, |lang| highlight(&lang, &block.code()))
            })
            .install(cx);
    }
    // Component reinstalls its text defaults whenever it projects the theme onto Base.
    install(cx);
    cx.observe_global::<gpui_base::Theme>(install).detach();
}

pub(super) fn diff_state(files: Vec<DiffFile>, cx: &mut Context<DiffState>) -> DiffState {
    // DiffState caches resolved colors on its background worker.
    cx.observe_global::<gpui_base::Theme>(|state, cx| {
        state.set_syntax_highlighter(highlighter(cx), cx);
    })
    .detach();
    DiffState::new(files, cx).with_syntax_highlighter(highlighter(cx))
}

pub(super) fn editor_factory() -> InputHighlighterFactory {
    Rc::new(|language| {
        Some(Box::new(SourceHighlighter {
            grammar: grammar(language)?,
            language: language.into(),
            tokens: Vec::new(),
            danger: None,
        }))
    })
}

struct SourceHighlighter {
    grammar: &'static Grammar,
    language: SharedString,
    tokens: Vec<Token>,
    danger: Option<Hsla>,
}

impl InputHighlighter for SourceHighlighter {
    fn language(&self) -> SharedString {
        SharedString::clone(&self.language)
    }

    fn update(
        &mut self,
        _: Option<InputEdit>,
        text: &Rope,
        _: bool,
        _: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        let source: Cow<'_, str> = text.slice(..).into();
        self.danger = Some(Theme::global(cx).danger);
        self.tokens.clear();
        limn::tokenize_into(
            &mut self.tokens,
            &source,
            Some(self.grammar),
            Some(limn::lang::all()),
        );
    }

    fn styles(&self, range: &Range<usize>, theme: &dyn HighlightStyleResolver) -> Styles {
        if range.is_empty() {
            return Vec::new();
        }
        let first = self
            .tokens
            .partition_point(|token| token.end as usize <= range.start);
        self.tokens
            .iter()
            .skip(first)
            .take_while(|token| (token.start as usize) < range.end)
            .map(|token| {
                let start = range.start.max(token.start as usize);
                let end = range.end.min(token.end as usize);
                (
                    start..end,
                    style(token.kind, theme, self.danger).unwrap_or_default(),
                )
            })
            .collect()
    }

    fn fold_ranges(&self, _: &Rope) -> Vec<FoldRange> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};
    use gpui_component::ThemeMode;

    #[gpui::test]
    fn theme_changes_keep_fences_and_hunks_highlighted(cx: &TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            install_markdown_highlighting(cx);
        });
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            cx.update(|cx| Theme::change(mode, None, cx));
            cx.run_until_parked();
            cx.update(|cx| {
                assert!(
                    TextViewDefaults::global(cx).has_code_block_highlighter(),
                    "changing appearance lost the fence highlighter"
                );
                let highlight = highlighter(cx);
                let function = Theme::global(cx).highlight_theme.style("function").unwrap();
                let source = "fn add<'a>(s: &'a str) {}";
                assert!(
                    highlight("rust", source).contains(&(3..6, function)),
                    "the declaration should use the current function color"
                );
                assert!(
                    highlight("unknown", source).is_empty(),
                    "unknown fences inherit the text color"
                );
                assert_eq!(
                    style(
                        TokenKind::Error,
                        Theme::global(cx).highlight_theme.as_ref(),
                        Some(Theme::global(cx).danger),
                    )
                    .and_then(|s| s.color),
                    Some(Theme::global(cx).danger)
                );
                assert_eq!(
                    grammar("MDX").map(Grammar::name),
                    grammar("markdown").map(Grammar::name)
                );
                assert_eq!(
                    grammar("PYI").map(Grammar::name),
                    grammar("python").map(Grammar::name)
                );
                assert_eq!(
                    grammar("KTM").map(Grammar::name),
                    grammar("kotlin").map(Grammar::name)
                );
            });
        }
    }

    #[gpui::test]
    fn source_view_clips_multiline_tokens_to_visible_byte_ranges(cx: &mut TestAppContext) {
        cx.add_empty_window().update(|window, cx| {
            gpui_component::init(cx);
            cx.new(|cx| {
                let source = "/* µ\nsecond line */ let a = 1;";
                let mut highlighter = editor_factory()("rust").unwrap();
                highlighter.update(None, &Rope::from_str(source), false, window, cx);
                let theme = Theme::global(cx).highlight_theme.as_ref();
                let start = source.find("second").unwrap();
                let end = source.find(" let").unwrap();
                assert_eq!(
                    highlighter.styles(&(start..end + 1), theme),
                    [
                        (start..end, theme.style("comment").unwrap()),
                        (end..end + 1, HighlightStyle::default()),
                    ]
                );
                assert!(
                    highlighter.styles(&(start..start), theme).is_empty(),
                    "an empty viewport has no runs"
                );
                EditorState::new(window, cx)
            });
        });
    }
}
