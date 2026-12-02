//! Lightweight pure-Rust syntax highlighter for fenced code blocks.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::theme::Theme;

/// Cross-line tokenizer state carried across lines of a single fenced code block.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HighlightState {
    /// Whether the tokenizer is currently inside an unclosed `/* ... */` block comment.
    in_block_comment: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Shell,
    Json,
    Toml,
    Yaml,
    Sql,
    Go,
    C,
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use",
    "where", "while",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

const JS_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];

const SHELL_KEYWORDS: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in",
    "local", "readonly", "return", "select", "then", "until", "while",
];

const DATA_KEYWORDS: &[&str] = &["true", "false", "null", "yes", "no"];

const SQL_KEYWORDS: &[&str] = &[
    "ALL", "ALTER", "AND", "AS", "ASC", "BY", "CASE", "CREATE", "DELETE", "DESC", "DISTINCT",
    "DROP", "ELSE", "END", "EXISTS", "FROM", "GROUP", "HAVING", "IN", "INDEX", "INNER", "INSERT",
    "INTO", "IS", "JOIN", "LEFT", "LIMIT", "NOT", "NULL", "OFFSET", "ON", "OR", "ORDER", "OUTER",
    "PRIMARY", "RIGHT", "SELECT", "SET", "TABLE", "THEN", "UNION", "UPDATE", "VALUES", "WHEN",
    "WHERE",
];

const GO_KEYWORDS: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "false",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "nil",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "true",
    "type",
    "var",
];

const C_KEYWORDS: &[&str] = &[
    "auto",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "constexpr",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "extern",
    "false",
    "for",
    "goto",
    "if",
    "inline",
    "namespace",
    "new",
    "nullptr",
    "private",
    "protected",
    "public",
    "return",
    "sizeof",
    "static",
    "struct",
    "switch",
    "template",
    "this",
    "throw",
    "true",
    "try",
    "typedef",
    "typename",
    "union",
    "using",
    "virtual",
    "volatile",
    "while",
];

impl Language {
    fn from_tag(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "python" | "py" => Some(Self::Python),
            "javascript" | "js" | "jsx" => Some(Self::JavaScript),
            "typescript" | "ts" | "tsx" => Some(Self::TypeScript),
            "bash" | "sh" | "zsh" | "shell" => Some(Self::Shell),
            "json" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            "yaml" | "yml" => Some(Self::Yaml),
            "sql" => Some(Self::Sql),
            "go" => Some(Self::Go),
            "c" | "h" | "cpp" | "cc" | "hpp" => Some(Self::C),
            _ => None,
        }
    }

    const fn line_comment(self) -> Option<&'static str> {
        match self {
            Self::Rust | Self::JavaScript | Self::TypeScript | Self::Go | Self::C => Some("//"),
            Self::Python | Self::Shell | Self::Toml | Self::Yaml => Some("#"),
            Self::Sql => Some("--"),
            Self::Json => None,
        }
    }

    const fn has_block_comments(self) -> bool {
        matches!(
            self,
            Self::Rust | Self::JavaScript | Self::TypeScript | Self::Go | Self::C | Self::Sql
        )
    }

    const fn has_backtick_strings(self) -> bool {
        matches!(self, Self::JavaScript | Self::TypeScript | Self::Go)
    }

    fn is_keyword(self, word: &str) -> bool {
        match self {
            Self::Rust => RUST_KEYWORDS.contains(&word),
            Self::Python => PYTHON_KEYWORDS.contains(&word),
            Self::JavaScript | Self::TypeScript => JS_KEYWORDS.contains(&word),
            Self::Shell => SHELL_KEYWORDS.contains(&word),
            Self::Json | Self::Toml | Self::Yaml => DATA_KEYWORDS.contains(&word),
            Self::Sql => SQL_KEYWORDS.iter().any(|kw| kw.eq_ignore_ascii_case(word)),
            Self::Go => GO_KEYWORDS.contains(&word),
            Self::C => C_KEYWORDS.contains(&word),
        }
    }

    fn is_primitive_type(self, word: &str) -> bool {
        match self {
            Self::Rust => matches!(
                word,
                "Self"
                    | "bool"
                    | "char"
                    | "f32"
                    | "f64"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "str"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
            ),
            Self::Python => matches!(
                word,
                "bool" | "bytes" | "dict" | "float" | "int" | "list" | "set" | "str" | "tuple"
            ),
            Self::TypeScript => matches!(
                word,
                "any"
                    | "bigint"
                    | "boolean"
                    | "never"
                    | "number"
                    | "object"
                    | "string"
                    | "symbol"
                    | "unknown"
            ),
            Self::Go => matches!(
                word,
                "any"
                    | "bool"
                    | "byte"
                    | "complex64"
                    | "complex128"
                    | "error"
                    | "float32"
                    | "float64"
                    | "int"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "rune"
                    | "string"
                    | "uint"
                    | "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
                    | "uintptr"
            ),
            Self::C => matches!(
                word,
                "bool"
                    | "char"
                    | "double"
                    | "float"
                    | "int"
                    | "int8_t"
                    | "int16_t"
                    | "int32_t"
                    | "int64_t"
                    | "long"
                    | "short"
                    | "size_t"
                    | "ssize_t"
                    | "uint8_t"
                    | "uint16_t"
                    | "uint32_t"
                    | "uint64_t"
                    | "unsigned"
                    | "void"
            ),
            Self::JavaScript | Self::Shell | Self::Json | Self::Toml | Self::Yaml | Self::Sql => {
                false
            }
        }
    }
}

/// Highlights a single line of a fenced code block using `lang` and cross-line `state`.
///
/// Falls back to a single `theme.md_code_block` span when `lang` is empty or unrecognized.
pub(crate) fn highlight_code_line(
    line: &str,
    lang: &str,
    state: &mut HighlightState,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let Some(language) = Language::from_tag(lang) else {
        return vec![Span::styled(line.to_owned(), theme.md_code_block)];
    };

    if line.is_empty() {
        return vec![Span::styled(String::new(), theme.md_code_block)];
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut rest = line;

    while !rest.is_empty() {
        if state.in_block_comment {
            if let Some(end) = rest.find("*/") {
                let len = end + 2;
                push_span(&mut spans, &rest[..len], theme.md_code_comment);
                rest = &rest[len..];
                state.in_block_comment = false;
            } else {
                push_span(&mut spans, rest, theme.md_code_comment);
                break;
            }
            continue;
        }

        if language.has_block_comments() && rest.starts_with("/*") {
            state.in_block_comment = true;
            if let Some(end) = rest[2..].find("*/") {
                let len = 2 + end + 2;
                push_span(&mut spans, &rest[..len], theme.md_code_comment);
                rest = &rest[len..];
                state.in_block_comment = false;
            } else {
                push_span(&mut spans, rest, theme.md_code_comment);
                break;
            }
            continue;
        }

        if let Some(prefix) = language.line_comment()
            && rest.starts_with(prefix)
        {
            push_span(&mut spans, rest, theme.md_code_comment);
            break;
        }

        let bytes = rest.as_bytes();
        let first = bytes[0];

        if first == b'"' || (first == b'`' && language.has_backtick_strings()) {
            let len = scan_quoted(rest, first);
            push_span(&mut spans, &rest[..len], theme.md_code_string);
            rest = &rest[len..];
            continue;
        }

        if first == b'\'' {
            if language == Language::Rust {
                if let Some(len) = scan_rust_char_literal(rest) {
                    push_span(&mut spans, &rest[..len], theme.md_code_string);
                    rest = &rest[len..];
                    continue;
                }
                push_span(&mut spans, "'", theme.md_code_block);
                rest = &rest[1..];
                continue;
            }
            let len = scan_quoted(rest, b'\'');
            push_span(&mut spans, &rest[..len], theme.md_code_string);
            rest = &rest[len..];
            continue;
        }

        if first.is_ascii_digit() {
            let len = scan_number(rest);
            push_span(&mut spans, &rest[..len], theme.md_code_number);
            rest = &rest[len..];
            continue;
        }

        if is_ident_start(first) {
            let len = scan_ident(rest);
            let word = &rest[..len];
            let style = if language.is_keyword(word) {
                theme.md_code_keyword
            } else if language.is_primitive_type(word) || is_pascal_case_type(word) {
                theme.md_code_type
            } else {
                theme.md_code_block
            };
            push_span(&mut spans, word, style);
            rest = &rest[len..];
            continue;
        }

        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        push_span(&mut spans, &rest[..ch_len], theme.md_code_block);
        rest = &rest[ch_len..];
    }

    spans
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

fn scan_quoted(text: &str, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_rust_char_literal(text: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if first != '\'' {
        return None;
    }
    let (_, next) = chars.next()?;
    if next == '\\' {
        let (_, escaped) = chars.next()?;
        if escaped == ' ' || escaped == '\t' {
            return None;
        }
        for (idx, ch) in chars {
            if ch == '\'' {
                return Some(idx + 1);
            }
            if ch == ' ' || ch == '\t' {
                return None;
            }
        }
        return None;
    }
    let (end_idx, closing) = chars.next()?;
    if closing == '\'' {
        Some(end_idx + 1)
    } else {
        None
    }
}

fn scan_number(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut i = 1;
    if bytes[0] == b'0'
        && i < bytes.len()
        && matches!(bytes[i], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }

    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        if j < bytes.len() && bytes[j].is_ascii_digit() {
            i = j;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        }
    }
    i
}

const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

const fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn scan_ident(text: &str) -> usize {
    text.bytes().take_while(|&b| is_ident_continue(b)).count()
}

fn is_pascal_case_type(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_uppercase) && bytes.iter().any(u8::is_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use crate::theme::Theme;

    use super::{HighlightState, highlight_code_line};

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
        assert_eq!(spans[0].content, "fn");
        assert_eq!(spans[0].style, theme.md_code_keyword);
        assert!(
            spans
                .iter()
                .any(|s| s.content == "usize" && s.style == theme.md_code_type)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "Result" && s.style == theme.md_code_type)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "// ok" && s.style == theme.md_code_comment)
        );
        // Rust lifetime `'a` is not treated as a string literal.
        assert!(!spans.iter().any(|s| s.style == theme.md_code_string));

        let char_spans = highlight_code_line(
            "let c = 'x'; let s = \"hi\"; let n = 42;",
            "rs",
            &mut state,
            &theme,
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == "'x'" && s.style == theme.md_code_string)
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == "\"hi\"" && s.style == theme.md_code_string)
        );
        assert!(
            char_spans
                .iter()
                .any(|s| s.content == "42" && s.style == theme.md_code_number)
        );
    }

    #[test]
    fn tracks_multiline_block_comments_across_lines() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let line1 = highlight_code_line("let x = 1; /* start", "rust", &mut state, &theme);
        assert!(state.in_block_comment);
        assert_eq!(line1.last().map(|s| s.style), Some(theme.md_code_comment));

        let line2 = highlight_code_line("still comment", "rust", &mut state, &theme);
        assert!(state.in_block_comment);
        assert_eq!(line2.len(), 1);
        assert_eq!(line2[0].style, theme.md_code_comment);

        let line3 = highlight_code_line("end */ return x;", "rust", &mut state, &theme);
        assert!(!state.in_block_comment);
        assert_eq!(line3[0].content, "end */");
        assert_eq!(line3[0].style, theme.md_code_comment);
        assert!(
            line3
                .iter()
                .any(|s| s.content == "return" && s.style == theme.md_code_keyword)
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
            assert_eq!(spans[0].style, theme.md_code_block);
        }
    }

    #[test]
    fn highlights_rust_static_lifetime_char_literals_and_numbers() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let spans = highlight_code_line(
            "fn f(s: &'static str) -> String { let c = 'a'; let n = 0xff; /* ok */ \"str\" }",
            "rust",
            &mut state,
            &theme,
        );

        assert!(!state.in_block_comment);
        assert!(
            spans
                .iter()
                .any(|s| s.content == "static" && s.style == theme.md_code_keyword)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "'a'" && s.style == theme.md_code_string)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "\"str\"" && s.style == theme.md_code_string)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "0xff" && s.style == theme.md_code_number)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "String" && s.style == theme.md_code_type)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "/* ok */" && s.style == theme.md_code_comment)
        );
    }

    #[test]
    fn highlights_keywords_strings_and_comments_across_languages() {
        let theme = Theme::default();
        let cases = [
            (
                "python",
                "def greet(name: str): return 'hi' # note",
                "def",
                Some("# note"),
                Some("'hi'"),
            ),
            (
                "json",
                "{\"enabled\": true, \"count\": 3.14e-2}",
                "true",
                None,
                Some("\"enabled\""),
            ),
            (
                "bash",
                "if [ -f \"a\" ]; then export X=1; fi # done",
                "export",
                Some("# done"),
                Some("\"a\""),
            ),
            (
                "typescript",
                "const msg: string = `hi ${x}`; // ts",
                "const",
                Some("// ts"),
                Some("`hi ${x}`"),
            ),
            (
                "sql",
                "select id from users where active = 1 -- query",
                "select",
                Some("-- query"),
                None,
            ),
        ];

        for (lang, line, keyword, comment, string_lit) in cases {
            let mut state = HighlightState::default();
            let spans = highlight_code_line(line, lang, &mut state, &theme);

            assert!(
                spans
                    .iter()
                    .any(|s| s.content == keyword && s.style == theme.md_code_keyword),
                "{lang}: expected keyword `{keyword}`"
            );
            if let Some(comment) = comment {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.content == comment && s.style == theme.md_code_comment),
                    "{lang}: expected comment `{comment}`"
                );
            }
            if let Some(string_lit) = string_lit {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.content == string_lit && s.style == theme.md_code_string),
                    "{lang}: expected string `{string_lit}`"
                );
            }
        }
    }

    #[test]
    fn highlights_rust_escaped_quote_and_backslash_char_literals() {
        let theme = Theme::default();
        let mut state = HighlightState::default();

        let spans = highlight_code_line(r"let a = '\''; let b = '\\';", "rust", &mut state, &theme);
        assert!(
            spans
                .iter()
                .any(|s| s.content == r"'\''" && s.style == theme.md_code_string)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == r"'\\'" && s.style == theme.md_code_string)
        );
    }
}
