//! YAML frontmatter parser for Markdown documents.

use std::collections::BTreeMap;

use saphyr::{LoadableYamlNode as _, Scalar, Yaml};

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
    /// Markdown body following the closing `---` or `...` delimiter.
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
/// Extracts the YAML document between the opening `---` line and the closing `---` or `...` line,
/// then parses it with YAML 1.2 (`saphyr`). Top-level mapping entries must have string keys
/// and scalar or scalar-sequence values.
pub fn parse(content: &str) -> Result<Frontmatter<'_>, FrontmatterError> {
    let Some(rest) = content
        .strip_prefix("---\r\n")
        .or_else(|| content.strip_prefix("---\n"))
    else {
        return Err(FrontmatterError::Missing);
    };

    let (header, body) = split_frontmatter(rest)?;
    let mut docs = Yaml::load_from_str(header)
        .map_err(|err| FrontmatterError::Malformed(err.to_string()))?
        .into_iter();

    let mut fields = BTreeMap::new();
    let mut lists = BTreeMap::new();

    match (docs.next(), docs.next()) {
        (None, _) => {}

        (Some(Yaml::Mapping(map)), None) => {
            for (raw_key, raw_value) in map {
                let key = match raw_key {
                    Yaml::Value(Scalar::String(key)) if !key.trim().is_empty() => key.into_owned(),
                    _ => {
                        return Err(FrontmatterError::Malformed(
                            "frontmatter keys must be non-empty strings".into(),
                        ));
                    }
                };

                match raw_value {
                    Yaml::Sequence(items) => {
                        let values = items
                            .into_iter()
                            .map(yaml_scalar_to_string)
                            .collect::<Result<Vec<_>, _>>()?;
                        lists.insert(key, values);
                    }
                    other => {
                        let value = yaml_scalar_to_string(other)?;
                        fields.insert(key, value);
                    }
                }
            }
        }

        (Some(_), None) => {
            return Err(FrontmatterError::Malformed(
                "frontmatter root must be a YAML mapping".into(),
            ));
        }

        (Some(_), Some(_)) => {
            return Err(FrontmatterError::Malformed(
                "frontmatter must contain a single YAML document".into(),
            ));
        }
    }

    Ok(Frontmatter {
        fields,
        lists,
        body,
    })
}

fn split_frontmatter(rest: &str) -> Result<(&str, &str), FrontmatterError> {
    let mut cursor = 0usize;
    while let Some((line, next_cursor)) = peek_line(rest, cursor) {
        if matches!(line.trim_end(), "---" | "...") {
            let header = &rest[..cursor];
            let body = rest[next_cursor..].trim_start_matches(['\r', '\n']);
            return Ok((header, body));
        }
        cursor = next_cursor;
    }

    Err(FrontmatterError::Malformed(
        "unclosed frontmatter block".into(),
    ))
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

fn yaml_scalar_to_string(value: Yaml<'_>) -> Result<String, FrontmatterError> {
    match value {
        Yaml::Value(Scalar::String(s)) => Ok(s.into_owned()),
        Yaml::Value(Scalar::FloatingPoint(f)) => Ok(f.to_string()),
        Yaml::Value(Scalar::Boolean(b)) => Ok(b.to_string()),
        Yaml::Value(Scalar::Integer(i)) => Ok(i.to_string()),
        Yaml::Value(Scalar::Null) => Ok(String::new()),
        Yaml::Mapping(_) => Err(FrontmatterError::Malformed(
            "nested YAML mappings are not supported in frontmatter".into(),
        )),
        Yaml::Sequence(_) => Err(FrontmatterError::Malformed(
            "nested YAML sequences are not supported in frontmatter".into(),
        )),
        Yaml::Alias(_) | Yaml::Tagged(..) | Yaml::Representation(..) | Yaml::BadValue => Err(
            FrontmatterError::Malformed("unsupported YAML value in frontmatter".into()),
        ),
    }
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
        assert_eq!(parsed.body, "Body\n");
    }

    #[test]
    fn parse_supports_yaml_1_2_features_and_empty_blocks() {
        let doc = indoc! {r#"
            ---
            name: demo # inline comment
            unicode: "hi \u2764"
            enabled: true
            count: 42
            ratio: 1.5
            mixed: [alpha, false, 7, null]
            ...

            Body after ellipsis.
        "#};

        let parsed = parse(doc).expect("parse YAML 1.2 features");
        assert_eq!(parsed.get("name"), Some("demo"));
        assert_eq!(parsed.get("unicode"), Some("hi ❤"));
        assert_eq!(parsed.get("enabled"), Some("true"));
        assert_eq!(parsed.get("count"), Some("42"));
        assert_eq!(parsed.get("ratio"), Some("1.5"));
        assert_eq!(
            parsed.get_list("mixed"),
            Some(
                &[
                    "alpha".to_owned(),
                    "false".to_owned(),
                    "7".to_owned(),
                    String::new(),
                ][..]
            )
        );
        assert_eq!(parsed.body, "Body after ellipsis.\n");

        let empty = parse("---\n---\nBody\n").expect("parse empty frontmatter");
        assert!(empty.fields.is_empty());
        assert!(empty.lists.is_empty());
        assert_eq!(empty.body, "Body\n");

        let comment_only = parse("---\n# only a comment\n...\nBody\n").expect("parse comment-only");
        assert!(comment_only.fields.is_empty());
        assert!(comment_only.lists.is_empty());
        assert_eq!(comment_only.body, "Body\n");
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
            "inconsistent indent",
            indoc! {"
                ---
                name: ok
                  bad: indent
                ---
            "},
        ),
        (
            "duplicate key",
            indoc! {"
                ---
                name: first
                name: second
                ---
            "},
        ),
        (
            "non-mapping root",
            indoc! {"
                ---
                - item
                ---
            "},
        ),
        (
            "non-string key",
            indoc! {"
                ---
                123: value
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
            "nested sequence",
            indoc! {"
                ---
                items:
                  - [a, b]
                ---
            "},
        ),
        (
            "sequence of mappings",
            indoc! {"
                ---
                items:
                  - child: bad
                ---
            "},
        ),
        (
            "misaligned sequence",
            indoc! {"
                ---
                items:
                  - ok
                 - bad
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
        (
            "tagged value",
            indoc! {"
                ---
                value: !custom hello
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
    fn yaml_scalar_to_string_rejects_unsupported_variants() {
        for value in [Yaml::Alias(0), Yaml::BadValue] {
            assert!(matches!(
                yaml_scalar_to_string(value),
                Err(FrontmatterError::Malformed(_))
            ));
        }
    }
}
