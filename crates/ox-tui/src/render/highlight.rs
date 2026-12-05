//! Syntax highlighter for fenced code blocks backed by `syntect` and `two-face`.

use std::sync::LazyLock;

use ratatui::style::Style;
use ratatui::text::Span;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use crate::style::theme::Theme;

/// Maximum line length in bytes passed to `syntect`.
///
/// Longer lines fall back to plain styling to avoid regex backtracking spikes.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 2048;

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

static SCOPES: LazyLock<ScopePrefixes> = LazyLock::new(ScopePrefixes::new);

struct ScopePrefixes {
    comment: Scope,
    string: Scope,
    number: Scope,
    keyword: Scope,
    storage_modifier: Scope,
    storage_type_function: Scope,
    entity_type: Scope,
    storage_type: Scope,
    support_type: Scope,
}

impl ScopePrefixes {
    fn new() -> Self {
        Self {
            comment: Scope::new("comment").expect("valid TextMate scope"),
            string: Scope::new("string").expect("valid TextMate scope"),
            number: Scope::new("constant.numeric").expect("valid TextMate scope"),
            keyword: Scope::new("keyword").expect("valid TextMate scope"),
            storage_modifier: Scope::new("storage.modifier").expect("valid TextMate scope"),
            storage_type_function: Scope::new("storage.type.function")
                .expect("valid TextMate scope"),
            entity_type: Scope::new("entity.name.type").expect("valid TextMate scope"),
            storage_type: Scope::new("storage.type").expect("valid TextMate scope"),
            support_type: Scope::new("support.type").expect("valid TextMate scope"),
        }
    }
}

/// Semantic token category mapped onto the active [`Theme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HighlightToken {
    Plain,
    Keyword,
    String,
    Comment,
    Number,
    Type,
}

impl HighlightToken {
    const fn style(self, theme: &Theme) -> Style {
        match self {
            Self::Plain => theme.markdown.code_block,
            Self::Keyword => theme.code.keyword,
            Self::String => theme.code.string,
            Self::Comment => theme.code.comment,
            Self::Number => theme.code.number,
            Self::Type => theme.code.type_name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveSyntax {
    name: String,
    parse_state: ParseState,
    scope_stack: ScopeStack,
}

/// Cross-line parser state carried across lines of a single fenced code block.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct HighlightState {
    active: Option<ActiveSyntax>,
}

/// Highlights a single line of a fenced code block using `lang` and cross-line `state`.
///
/// Falls back to a single `theme.markdown.code_block` span when `lang` is empty, unrecognized, or the
/// line exceeds `MAX_HIGHLIGHT_LINE_BYTES`.
pub(crate) fn highlight_code_line(
    line: &str,
    lang: &str,
    state: &mut HighlightState,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if line.is_empty() || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return vec![Span::styled(line.to_owned(), theme.markdown.code_block)];
    }

    let Some(syntax) = find_syntax(lang) else {
        return vec![Span::styled(line.to_owned(), theme.markdown.code_block)];
    };

    let active = match state.active.as_mut() {
        Some(active) if active.name == syntax.name => active,
        _ => state.active.insert(ActiveSyntax {
            name: syntax.name.clone(),
            parse_state: ParseState::new(syntax),
            scope_stack: ScopeStack::new(),
        }),
    };

    let mut owned = String::with_capacity(line.len() + 1);
    owned.push_str(line);
    if !owned.ends_with('\n') {
        owned.push('\n');
    }

    let Ok(ops) = active.parse_state.parse_line(&owned, &SYNTAX_SET) else {
        return vec![Span::styled(line.to_owned(), theme.markdown.code_block)];
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pos = 0;

    for (offset, op) in ops {
        let clamped = offset.min(line.len());
        if clamped > pos {
            let token = classify_scope(&active.scope_stack);
            push_span(&mut spans, &line[pos..clamped], token.style(theme));
            pos = clamped;
        }
        _ = active.scope_stack.apply(&op);
    }

    if pos < line.len() {
        let token = classify_scope(&active.scope_stack);
        push_span(&mut spans, &line[pos..], token.style(theme));
    }

    spans
}

fn find_syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let token = lang
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()
        .filter(|s| !s.is_empty())?;
    SYNTAX_SET.find_syntax_by_token(token)
}

fn classify_scope(stack: &ScopeStack) -> HighlightToken {
    let scopes = stack.as_slice();
    let p = &*SCOPES;

    if scopes.iter().any(|s| p.comment.is_prefix_of(*s)) {
        return HighlightToken::Comment;
    }
    if scopes.iter().any(|s| p.string.is_prefix_of(*s)) {
        return HighlightToken::String;
    }
    if scopes.iter().any(|s| p.number.is_prefix_of(*s)) {
        return HighlightToken::Number;
    }
    if scopes.iter().any(|s| {
        p.keyword.is_prefix_of(*s)
            || p.storage_modifier.is_prefix_of(*s)
            || p.storage_type_function.is_prefix_of(*s)
    }) {
        return HighlightToken::Keyword;
    }
    if scopes.iter().any(|s| {
        p.entity_type.is_prefix_of(*s)
            || p.storage_type.is_prefix_of(*s)
            || p.support_type.is_prefix_of(*s)
    }) {
        return HighlightToken::Type;
    }

    HighlightToken::Plain
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_owned(), style));
}

#[cfg(test)]
mod tests {
    use crate::style::theme::Theme;

    use super::{HighlightState, MAX_HIGHLIGHT_LINE_BYTES, highlight_code_line};

    #[test]
    fn highlights_rust_keywords_types_strings_numbers_comments_and_lifetimes() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let spans = highlight_code_line(
            "fn parse<'a>(n: usize) -> Result<String> { // ok",
            "rust",
            &mut state,
            &theme,
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "fn" && s.style == theme.code.keyword)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "usize" && s.style == theme.code.type_name)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "Result" && s.style == theme.code.type_name)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "// ok" && s.style == theme.code.comment)
        );
        assert!(!spans.iter().any(|s| s.style == theme.code.string));

        let char_spans = highlight_code_line(
            r#"let c = 'x'; let s = "hi"; let n = 42;"#,
            "rs",
            &mut state,
            &theme,
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == "'x'" && s.style == theme.code.string)
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == r#""hi""# && s.style == theme.code.string)
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == "42" && s.style == theme.code.number)
        );
    }

    #[test]
    fn tracks_multiline_block_comments_across_lines() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let line1 = highlight_code_line("let x = 1; /* start", "rust", &mut state, &theme);
        assert_eq!(line1.last().map(|s| s.style), Some(theme.code.comment));

        let line2 = highlight_code_line("still comment", "rust", &mut state, &theme);
        assert_eq!(line2.len(), 1);
        assert_eq!(line2[0].style, theme.code.comment);

        let line3 = highlight_code_line("end */ return x;", "rust", &mut state, &theme);
        assert_eq!(line3[0].content, "end */");
        assert_eq!(line3[0].style, theme.code.comment);
        assert!(
            line3
                .iter()
                .any(|s| s.content == "return" && s.style == theme.code.keyword)
        );
    }

    #[test]
    fn falls_back_to_plain_code_block_for_unknown_or_empty_language() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        for lang in ["", "unknown-lang"] {
            let spans = highlight_code_line("fn main() {}", lang, &mut state, &theme);
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].content, "fn main() {}");
            assert_eq!(spans[0].style, theme.markdown.code_block);
        }
    }

    #[test]
    fn bypasses_highlighting_for_lines_exceeding_max_bytes() {
        let theme = Theme::default();
        let mut state = HighlightState::default();
        let long_line = format!(r#"let x = "{}";"#, "a".repeat(MAX_HIGHLIGHT_LINE_BYTES));

        let spans = highlight_code_line(&long_line, "rust", &mut state, &theme);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, long_line);
        assert_eq!(spans[0].style, theme.markdown.code_block);
    }

    #[test]
    fn highlights_keywords_strings_and_comments_across_languages() {
        let theme = Theme::default();
        let cases = [
            (
                "python",
                "def greet(name: str): return 'hi' # note",
                Some("return"),
                Some("# note"),
                Some("'hi'"),
            ),
            (
                "bash",
                r#"if [ -f "a" ]; then export X=1; fi # done"#,
                Some("if"),
                Some("# done"),
                Some(r#""a""#),
            ),
            (
                "typescript",
                "return `hi ${x}`; // ts",
                Some("return"),
                Some("// ts"),
                Some("`hi ${x}`"),
            ),
            (
                "toml",
                r#"name = "ox" # pkg"#,
                None,
                Some("# pkg"),
                Some(r#""ox""#),
            ),
            (
                "json",
                r#"{"enabled": true, "count": 42}"#,
                None,
                None,
                Some(r#""enabled""#),
            ),
            (
                "nix",
                r#"let x = "hello"; in x # nix"#,
                Some("let"),
                Some("# nix"),
                Some(r#""hello""#),
            ),
            ("dockerfile", "FROM alpine:3.20", Some("FROM"), None, None),
            (
                "dockerfile",
                "# base image",
                None,
                Some("# base image"),
                None,
            ),
        ];

        for (lang, line, keyword, comment, string_lit) in cases {
            let mut state = HighlightState::default();
            let spans = highlight_code_line(line, lang, &mut state, &theme);

            if let Some(keyword) = keyword {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.content.contains(keyword) && s.style == theme.code.keyword),
                    "{lang}: expected keyword `{keyword}` in {spans:?}"
                );
            }
            if let Some(comment) = comment {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.content == comment && s.style == theme.code.comment),
                    "{lang}: expected comment `{comment}` in {spans:?}"
                );
            }
            if let Some(string_lit) = string_lit {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.content == string_lit && s.style == theme.code.string),
                    "{lang}: expected string `{string_lit}` in {spans:?}"
                );
            }
        }
    }

    #[test]
    fn handles_info_string_attributes_and_multibyte_utf8() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let spans = highlight_code_line(
            r#"fn greet() { let s = "你好"; // 注释"#,
            "rust,no_run",
            &mut state,
            &theme,
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "fn" && s.style == theme.code.keyword)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == r#""你好""# && s.style == theme.code.string)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "// 注释" && s.style == theme.code.comment)
        );
    }
}
