//! Syntax highlighter for fenced code blocks backed by `syntect` and `two-face`.

use std::sync::LazyLock;

use ratatui::style::Style;
use ratatui::text::Span;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use crate::style::theme::Theme;

/// Longer lines fall back to plain styling to avoid `syntect` regex backtracking spikes.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 2048;

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

static SCOPE_RULES: LazyLock<[(Scope, HighlightToken); 9]> = LazyLock::new(|| {
    [
        ("comment", HighlightToken::Comment),
        ("string", HighlightToken::String),
        ("constant.numeric", HighlightToken::Number),
        ("keyword", HighlightToken::Keyword),
        ("storage.modifier", HighlightToken::Keyword),
        ("storage.type.function", HighlightToken::Keyword),
        ("entity.name.type", HighlightToken::Type),
        ("storage.type", HighlightToken::Type),
        ("support.type", HighlightToken::Type),
    ]
    .map(|(prefix, token)| (Scope::new(prefix).expect("valid TextMate scope"), token))
});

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

#[derive(Debug, Clone)]
struct ActiveSyntax {
    parse_state: ParseState,
    scope_stack: ScopeStack,
}

/// Cross-line parser state carried across lines of a single fenced code block.
#[derive(Debug, Clone, Default)]
pub(crate) struct HighlightState {
    active: Option<ActiveSyntax>,
    line_buf: String,
}

impl HighlightState {
    pub(crate) fn for_lang(lang: &str) -> Self {
        let active = find_syntax(lang).map(|syntax| ActiveSyntax {
            parse_state: ParseState::new(syntax),
            scope_stack: ScopeStack::new(),
        });
        Self {
            active,
            line_buf: String::new(),
        }
    }

    pub(crate) const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Falls back to a single `theme.markdown.code_block` span when inactive, empty, or over
    /// `MAX_HIGHLIGHT_LINE_BYTES`.
    pub(crate) fn highlight_line(&mut self, line: &str, theme: &Theme) -> Vec<Span<'static>> {
        let clean = crate::sanitize_body_line(line);
        let line = clean.as_ref();
        if line.is_empty() || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return vec![Span::styled(line.to_owned(), theme.markdown.code_block)];
        }

        let Some(active) = self.active.as_mut() else {
            return vec![Span::styled(line.to_owned(), theme.markdown.code_block)];
        };

        self.line_buf.clear();
        self.line_buf.reserve(line.len() + 1);
        self.line_buf.push_str(line);
        if !self.line_buf.ends_with('\n') {
            self.line_buf.push('\n');
        }

        let Ok(ops) = active.parse_state.parse_line(&self.line_buf, &SYNTAX_SET) else {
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
    SCOPE_RULES
        .iter()
        .find_map(|&(prefix, token)| {
            scopes
                .iter()
                .any(|scope| prefix.is_prefix_of(*scope))
                .then_some(token)
        })
        .unwrap_or(HighlightToken::Plain)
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
    use super::{HighlightState, MAX_HIGHLIGHT_LINE_BYTES};
    use crate::style::theme::Theme;

    #[test]
    fn highlights_rust_keywords_types_strings_numbers_comments_and_lifetimes() {
        let theme = Theme::default();
        let mut rust_state = HighlightState::for_lang("rust");

        let spans =
            rust_state.highlight_line("fn parse<'a>(n: usize) -> Result<String> { // ok", &theme);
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

        let mut rs_state = HighlightState::for_lang("rs");
        let char_spans =
            rs_state.highlight_line(r#"let c = 'x'; let s = "hi"; let n = 42;"#, &theme);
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
        let mut state = HighlightState::for_lang("rust");

        let line1 = state.highlight_line("let x = 1; /* start", &theme);
        assert_eq!(line1.last().map(|s| s.style), Some(theme.code.comment));

        let line2 = state.highlight_line("still comment", &theme);
        assert_eq!(line2.len(), 1);
        assert_eq!(line2[0].style, theme.code.comment);

        let line3 = state.highlight_line("end */ return x;", &theme);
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

        for lang in ["", "unknown-lang"] {
            let mut state = HighlightState::for_lang(lang);
            let spans = state.highlight_line("fn main() {}", &theme);
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].content, "fn main() {}");
            assert_eq!(spans[0].style, theme.markdown.code_block);
        }
    }

    #[test]
    fn bypasses_highlighting_for_lines_exceeding_max_bytes() {
        let theme = Theme::default();
        let mut state = HighlightState::for_lang("rust");
        let long_line = format!(r#"let x = "{}";"#, "a".repeat(MAX_HIGHLIGHT_LINE_BYTES));

        let spans = state.highlight_line(&long_line, &theme);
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
            let mut state = HighlightState::for_lang(lang);
            let spans = state.highlight_line(line, &theme);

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
        let mut state = HighlightState::for_lang("rust,no_run");

        let spans = state.highlight_line(r#"fn greet() { let s = "你好"; // 注释"#, &theme);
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

    #[test]
    fn sanitizes_escape_and_control_sequences_while_preserving_highlighting() {
        let theme = Theme::default();
        let mut state = HighlightState::for_lang("rust");

        let spans = state.highlight_line(
            "fn \x1b]52;c;ZGF0YQ==\x07main() { \x1b[31m42\x1b[0m\x07 }",
            &theme,
        );
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "fn main() { 42 }");
        assert!(
            spans
                .iter()
                .any(|s| s.content == "fn" && s.style == theme.code.keyword)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "42" && s.style == theme.code.number)
        );

        let mut plain = HighlightState::for_lang("");
        let plain_spans = plain.highlight_line("raw\x1b[2J\x07\u{009b}1m", &theme);
        assert_eq!(plain_spans.len(), 1);
        assert!(!plain_spans[0].content.chars().any(char::is_control));
        assert!(plain_spans[0].content.starts_with("raw"));
    }
}
