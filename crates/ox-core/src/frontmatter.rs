//! Lightweight YAML frontmatter parser for Markdown documents.

use std::collections::BTreeMap;

/// Errors produced while parsing YAML frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrontmatterError {
    /// Document did not begin with a `---` YAML frontmatter delimiter.
    #[error("missing YAML frontmatter")]
    Missing,

    /// Frontmatter block was unclosed or contained malformed syntax.
    #[error("malformed YAML frontmatter: {0}")]
    Malformed(String),
}

/// Parsed YAML frontmatter fields and remaining Markdown body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontmatter<'a> {
    /// Scalar key-value fields parsed from the frontmatter block.
    pub fields: BTreeMap<String, String>,
    /// Sequence (list) fields parsed from the frontmatter block.
    pub lists: BTreeMap<String, Vec<String>>,
    /// Markdown body following the closing `---` delimiter.
    pub body: &'a str,
}

impl Frontmatter<'_> {
    /// Returns the non-empty scalar value for `key`, if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// Returns the sequence values for `key`, if present.
    pub fn get_list(&self, key: &str) -> Option<&[String]> {
        self.lists.get(key).map(Vec::as_slice)
    }
}

/// Parses a leading `---` YAML frontmatter block and returns its fields and remaining body.
///
/// Supports single-line unquoted, single-quoted, and double-quoted scalars, folded (`>`, `>-`,
/// `>+`) and literal (`|`, `|-`, `|+`) block scalars, block sequences (`- item`), and flow
/// sequences (`[a, b]`). Blank lines and `#` comments inside the block are ignored.
pub fn parse(content: &str) -> Result<Frontmatter<'_>, FrontmatterError> {
    let Some(rest) = content
        .strip_prefix("---\r\n")
        .or_else(|| content.strip_prefix("---\n"))
    else {
        return Err(FrontmatterError::Missing);
    };

    let mut fields = BTreeMap::new();
    let mut lists = BTreeMap::new();
    let mut body_offset: Option<usize> = None;
    let mut cursor = 0usize;

    while let Some((line, next_cursor)) = peek_line(rest, cursor) {
        cursor = next_cursor;
        let trimmed = line.trim();
        if trimmed == "---" {
            body_offset = Some(cursor);
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err(FrontmatterError::Malformed(format!(
                "unexpected indentation in `{trimmed}`"
            )));
        }

        let Some((key, raw_value)) = line.split_once(':') else {
            return Err(FrontmatterError::Malformed(format!(
                "expected `key: value`, got `{trimmed}`"
            )));
        };

        let key = key.trim();
        if key.is_empty() {
            return Err(FrontmatterError::Malformed(format!(
                "empty frontmatter key in `{trimmed}`"
            )));
        }

        let raw_value = raw_value.trim();

        if let Some((style, chomping)) =
            parse_block_scalar_header(raw_value).map_err(FrontmatterError::Malformed)?
        {
            let value = parse_block_scalar(rest, &mut cursor, style, chomping);
            lists.remove(key);
            fields.insert(key.to_owned(), value);
            continue;
        }

        if raw_value.starts_with('[') {
            let items = parse_flow_sequence(raw_value).map_err(FrontmatterError::Malformed)?;
            fields.remove(key);
            lists.insert(key.to_owned(), items);
            continue;
        }

        if raw_value.is_empty() {
            if let Some(items) = parse_block_sequence(rest, &mut cursor)? {
                fields.remove(key);
                lists.insert(key.to_owned(), items);
            } else {
                lists.remove(key);
                fields.insert(key.to_owned(), String::new());
            }
            continue;
        }

        let value = parse_yaml_scalar(raw_value).map_err(FrontmatterError::Malformed)?;
        lists.remove(key);
        fields.insert(key.to_owned(), value);
    }

    let Some(offset) = body_offset else {
        return Err(FrontmatterError::Malformed(
            "unclosed frontmatter block".into(),
        ));
    };

    let body = rest[offset..].trim_start_matches(['\r', '\n']);
    Ok(Frontmatter {
        fields,
        lists,
        body,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockStyle {
    Folded,
    Literal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chomping {
    Clip,
    Strip,
    Keep,
}

fn peek_line(text: &str, cursor: usize) -> Option<(&str, usize)> {
    if cursor >= text.len() {
        return None;
    }
    let slice = &text[cursor..];
    if let Some(idx) = slice.find('\n') {
        let line = slice[..idx].strip_suffix('\r').unwrap_or(&slice[..idx]);
        Some((line, cursor + idx + 1))
    } else {
        let line = slice.strip_suffix('\r').unwrap_or(slice);
        Some((line, text.len()))
    }
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn strip_sequence_dash(s: &str) -> Option<&str> {
    if s == "-" {
        Some("")
    } else {
        s.strip_prefix("- ")
    }
}

fn parse_block_scalar_header(raw: &str) -> Result<Option<(BlockStyle, Chomping)>, String> {
    let mut chars = raw.chars();
    let style = match chars.next() {
        Some('>') => BlockStyle::Folded,
        Some('|') => BlockStyle::Literal,
        _ => return Ok(None),
    };

    let rest = chars.as_str();
    let (chomping, after) = if let Some(after) = rest.strip_prefix('-') {
        (Chomping::Strip, after)
    } else if let Some(after) = rest.strip_prefix('+') {
        (Chomping::Keep, after)
    } else {
        (Chomping::Clip, rest)
    };

    let trailing = after.trim_start();
    if trailing.is_empty() || (after.len() > trailing.len() && trailing.starts_with('#')) {
        Ok(Some((style, chomping)))
    } else {
        Err(format!("invalid block scalar header `{raw}`"))
    }
}

fn parse_block_scalar(
    text: &str,
    cursor: &mut usize,
    style: BlockStyle,
    chomping: Chomping,
) -> String {
    let mut base_indent: Option<usize> = None;
    let mut lines: Vec<&str> = Vec::new();

    while let Some((line, next_cursor)) = peek_line(text, *cursor) {
        if line.trim().is_empty() {
            lines.push("");
            *cursor = next_cursor;
            continue;
        }

        let indent = leading_spaces(line);
        let required_indent = match base_indent {
            Some(base) => base,
            None if indent > 0 => {
                base_indent = Some(indent);
                indent
            }
            None => break,
        };

        if indent < required_indent {
            break;
        }

        lines.push(&line[required_indent..]);
        *cursor = next_cursor;
    }

    let trailing_blanks = lines
        .iter()
        .rev()
        .take_while(|line| line.is_empty())
        .count();
    let content_end = lines.len() - trailing_blanks;
    let content_lines = &lines[..content_end];

    if content_lines.is_empty() {
        return match chomping {
            Chomping::Strip | Chomping::Clip => String::new(),
            Chomping::Keep => "\n".repeat(trailing_blanks),
        };
    }

    let mut out = match style {
        BlockStyle::Literal => content_lines.join("\n"),
        BlockStyle::Folded => fold_block_lines(content_lines),
    };

    match chomping {
        Chomping::Strip => {}
        Chomping::Clip => out.push('\n'),
        Chomping::Keep => {
            out.push('\n');
            for _ in 0..trailing_blanks {
                out.push('\n');
            }
        }
    }

    out
}

fn fold_block_lines(content_lines: &[&str]) -> String {
    let mut out = String::new();
    let mut prev_more_indented = false;
    let mut blank_run = 0usize;
    let mut saw_content = false;

    for &line in content_lines {
        if line.is_empty() {
            if saw_content {
                blank_run += 1;
            } else {
                out.push('\n');
            }
            continue;
        }

        let more_indented = line.starts_with([' ', '\t']);
        if saw_content {
            if blank_run > 0 {
                if prev_more_indented || more_indented {
                    out.push('\n');
                }
                for _ in 0..blank_run {
                    out.push('\n');
                }
            } else if prev_more_indented || more_indented {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }

        out.push_str(line);
        saw_content = true;
        prev_more_indented = more_indented;
        blank_run = 0;
    }

    out
}

fn parse_block_sequence(
    text: &str,
    cursor: &mut usize,
) -> Result<Option<Vec<String>>, FrontmatterError> {
    let mut scan = *cursor;
    let seq_indent = loop {
        let Some((line, next_cursor)) = peek_line(text, scan) else {
            return Ok(None);
        };
        let trimmed = line.trim();
        if trimmed == "---" {
            return Ok(None);
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            scan = next_cursor;
            continue;
        }
        let indent = leading_spaces(line);
        if strip_sequence_dash(&line[indent..]).is_some() {
            break indent;
        }
        if indent > 0 {
            return Err(FrontmatterError::Malformed(format!(
                "expected sequence item `- ...`, got `{trimmed}`"
            )));
        }
        return Ok(None);
    };

    let mut items = Vec::new();
    *cursor = scan;

    while let Some((line, next_cursor)) = peek_line(text, *cursor) {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *cursor = next_cursor;
            continue;
        }

        let indent = leading_spaces(line);
        if indent == seq_indent
            && let Some(item_raw) = strip_sequence_dash(&line[indent..])
        {
            *cursor = next_cursor;
            let value = parse_yaml_scalar(item_raw.trim()).map_err(FrontmatterError::Malformed)?;
            items.push(value);
            continue;
        }

        if indent > seq_indent {
            return Err(FrontmatterError::Malformed(format!(
                "unexpected indentation in sequence: `{trimmed}`"
            )));
        }

        break;
    }

    Ok(Some(items))
}

fn parse_flow_sequence(raw: &str) -> Result<Vec<String>, String> {
    let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err("unclosed flow sequence".into());
    };

    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let bytes = inner.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b',' => {
                    let part = inner[start..i].trim();
                    if part.is_empty() {
                        return Err("empty item in flow sequence".into());
                    }
                    items.push(parse_yaml_scalar(part)?);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }

    if in_double {
        return Err("unclosed double-quoted string".into());
    }
    if in_single {
        return Err("unclosed single-quoted string".into());
    }

    let tail = inner[start..].trim();
    if !tail.is_empty() {
        items.push(parse_yaml_scalar(tail)?);
    }

    Ok(items)
}

fn parse_yaml_scalar(raw: &str) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('"') {
        let Some(inner) = inner.strip_suffix('"') else {
            return Err("unclosed double-quoted string".into());
        };
        return unescape_double_quoted(inner);
    }

    if let Some(inner) = raw.strip_prefix('\'') {
        let Some(inner) = inner.strip_suffix('\'') else {
            return Err("unclosed single-quoted string".into());
        };
        return Ok(inner.replace("''", "'"));
    }

    Ok(raw.to_owned())
}

fn unescape_double_quoted(inner: &str) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => return Err("trailing escape in double-quoted string".into()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn parse_extracts_fields_comments_and_body() {
        let doc = indoc! {"
            ---
            # Comment inside frontmatter
            name: rust
            description: Rust guidelines
            extra: kept
            ---

            # Rust

            Follow clippy.
        "};

        let parsed = parse(doc).expect("parse frontmatter");
        assert_eq!(parsed.get("name"), Some("rust"));
        assert_eq!(parsed.get("description"), Some("Rust guidelines"));
        assert_eq!(parsed.get("extra"), Some("kept"));
        assert_eq!(parsed.get("missing"), None);
        assert_eq!(
            parsed.body,
            indoc! {"
                # Rust

                Follow clippy.
            "}
        );
    }

    #[test]
    fn parse_handles_quotes_escapes_and_crlf() {
        let crlf = indoc! {r#"
            ---
            name: "demo"
            description: 'It''s a "demo"'
            ---

            Body
        "#}
        .replace('\n', "\r\n");
        let parsed = parse(&crlf).expect("parse crlf");
        assert_eq!(parsed.get("name"), Some("demo"));
        assert_eq!(parsed.get("description"), Some("It's a \"demo\""));
        assert_eq!(parsed.body, "Body\r\n");

        let escaped = indoc! {r#"
            ---
            name: "a\\b"
            description: "line1\n\t\"ok\""
            ---
            Body
        "#};
        let parsed = parse(escaped).expect("parse escapes");
        assert_eq!(parsed.get("name"), Some("a\\b"));
        assert_eq!(parsed.get("description"), Some("line1\n\t\"ok\""));
        assert_eq!(parsed.body, "Body\n");
    }

    const MALFORMED_CASES: &[(&str, &str)] = &[
        (
            "unclosed block",
            indoc! {"
                ---
                name: demo
            "},
        ),
        (
            "empty key",
            indoc! {"
                ---
                : value
                ---
            "},
        ),
        (
            "missing colon",
            indoc! {"
                ---
                not-a-pair
                ---
            "},
        ),
        (
            "unclosed double quote",
            indoc! {r#"
                ---
                name: "unclosed
                ---
            "#},
        ),
        (
            "unclosed single quote",
            indoc! {"
                ---
                name: 'unclosed
                ---
            "},
        ),
        (
            "trailing escape",
            indoc! {r#"
                ---
                name: "trailing\
                ---
            "#},
        ),
        (
            "top-level indent",
            indoc! {"
                ---
                  indented: bad
                ---
            "},
        ),
        (
            "bad block header",
            indoc! {"
                ---
                description: >--
                  text
                ---
            "},
        ),
        (
            "nested mapping",
            indoc! {"
                ---
                nested:
                  child: bad
                ---
            "},
        ),
        (
            "over-indented sequence",
            indoc! {"
                ---
                items:
                  - ok
                    - deep
                ---
            "},
        ),
        (
            "unclosed flow sequence",
            indoc! {"
                ---
                items: [a, b
                ---
            "},
        ),
        (
            "empty flow item",
            indoc! {"
                ---
                items: [a, , b]
                ---
            "},
        ),
        (
            "unclosed flow double quote",
            indoc! {r#"
                ---
                items: ["open]
                ---
            "#},
        ),
        (
            "unclosed flow single quote",
            indoc! {"
                ---
                items: ['open]
                ---
            "},
        ),
    ];

    #[test]
    fn parse_rejects_missing_and_malformed_frontmatter() {
        assert_eq!(parse("no frontmatter"), Err(FrontmatterError::Missing));

        for (label, doc) in MALFORMED_CASES {
            assert!(
                matches!(parse(doc), Err(FrontmatterError::Malformed(_))),
                "case `{label}`"
            );
        }
    }

    #[test]
    fn parse_supports_folded_and_literal_block_scalars() {
        let doc = indoc! {"
            ---
            folded_strip: >- # folded without trailing newline
              First line
              second line.

              Second paragraph
                more indented
              back to base.

            folded_clip: >
              Clipped
              text.
            folded_keep: >+
              Kept
              text.

            literal_strip: |-
              line 1
              line 2
            literal_clip: |
              line 1
              line 2
            literal_keep: |+
              line 1

            empty_strip: >-
            empty_clip: |
            empty_keep: |+

            leading_blank: >-

              after blank
            ---

            Body.
        "};

        let parsed = parse(doc).expect("parse block scalars");
        assert_eq!(
            parsed.get("folded_strip"),
            Some(indoc! {"
                First line second line.
                Second paragraph
                  more indented
                back to base."
            })
        );
        assert_eq!(parsed.get("folded_clip"), Some("Clipped text.\n"));
        assert_eq!(parsed.get("folded_keep"), Some("Kept text.\n\n"));
        assert_eq!(parsed.get("literal_strip"), Some("line 1\nline 2"));
        assert_eq!(parsed.get("literal_clip"), Some("line 1\nline 2\n"));
        assert_eq!(parsed.get("literal_keep"), Some("line 1\n\n"));
        assert_eq!(parsed.get("empty_strip"), None);
        assert_eq!(parsed.get("empty_clip"), None);
        assert_eq!(parsed.get("empty_keep"), Some("\n"));
        assert_eq!(parsed.get("leading_blank"), Some("\nafter blank"));
        assert_eq!(parsed.body, "Body.\n");
    }

    #[test]
    fn parse_supports_block_and_flow_sequences() {
        let doc = indoc! {r#"
            ---
            name: demo
            empty_scalar:
            on_files:
              # comment before item
              - "*.rs"
              - 'Cargo.toml'

              - docs/reference/core/performance.md
              -
            zero_indent:
            - first
            - second
            flow_items: [edit, "write, patch", 'it''s', "a\"b\\c",]
            empty_flow: []
            override_key: scalar
            override_key:
              - list_val
            ---
            Body
        "#};

        let parsed = parse(doc).expect("parse sequences");
        assert_eq!(parsed.get("name"), Some("demo"));
        assert_eq!(parsed.get("empty_scalar"), None);
        assert_eq!(parsed.get_list("empty_scalar"), None);
        assert_eq!(
            parsed.get_list("on_files"),
            Some(
                &[
                    "*.rs".to_owned(),
                    "Cargo.toml".to_owned(),
                    "docs/reference/core/performance.md".to_owned(),
                    String::new(),
                ][..]
            )
        );
        assert_eq!(
            parsed.get_list("zero_indent"),
            Some(&["first".to_owned(), "second".to_owned()][..])
        );
        assert_eq!(
            parsed.get_list("flow_items"),
            Some(
                &[
                    "edit".to_owned(),
                    "write, patch".to_owned(),
                    "it's".to_owned(),
                    "a\"b\\c".to_owned(),
                ][..]
            )
        );
        assert_eq!(parsed.get_list("empty_flow"), Some(&[][..]));
        assert_eq!(parsed.get("override_key"), None);
        assert_eq!(
            parsed.get_list("override_key"),
            Some(&["list_val".to_owned()][..])
        );
        assert_eq!(parsed.body, "Body\n");
    }
}
