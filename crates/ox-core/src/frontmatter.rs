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
    /// Key-value fields parsed from the frontmatter block.
    pub fields: BTreeMap<String, String>,
    /// Markdown body following the closing `---` delimiter.
    pub body: &'a str,
}

impl Frontmatter<'_> {
    /// Returns the non-empty value for `key`, if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }
}

/// Parses a leading `---` YAML frontmatter block and returns its fields and remaining body.
///
/// Supports single-line unquoted, single-quoted, and double-quoted scalar values. Blank lines and
/// `#` comment lines inside the frontmatter block are ignored.
pub fn parse(content: &str) -> Result<Frontmatter<'_>, FrontmatterError> {
    let Some(rest) = content
        .strip_prefix("---\r\n")
        .or_else(|| content.strip_prefix("---\n"))
    else {
        return Err(FrontmatterError::Missing);
    };

    let mut fields = BTreeMap::new();
    let mut body_offset: Option<usize> = None;
    let mut cursor = 0usize;

    for line in rest.split_inclusive('\n') {
        cursor += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            body_offset = Some(cursor);
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let Some((key, raw_value)) = trimmed.split_once(':') else {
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
        let value = parse_yaml_scalar(raw_value.trim()).map_err(FrontmatterError::Malformed)?;
        fields.insert(key.to_owned(), value);
    }

    let Some(offset) = body_offset else {
        return Err(FrontmatterError::Malformed(
            "unclosed frontmatter block".into(),
        ));
    };

    let body = rest[offset..].trim_start_matches(['\r', '\n']);
    Ok(Frontmatter { fields, body })
}

fn parse_yaml_scalar(raw: &str) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('"') {
        let Some(inner) = inner.strip_suffix('"') else {
            return Err("unclosed double-quoted string".into());
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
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
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }

    if let Some(inner) = raw.strip_prefix('\'') {
        let Some(inner) = inner.strip_suffix('\'') else {
            return Err("unclosed single-quoted string".into());
        };
        return Ok(inner.replace("''", "'"));
    }

    Ok(raw.to_owned())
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
        let crlf = indoc! {"
            ---
            name: \"demo\"
            description: 'It''s a \"demo\"'
            ---

            Body
        "}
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
    fn parse_rejects_missing_and_malformed_frontmatter() {
        assert_eq!(parse("no frontmatter"), Err(FrontmatterError::Missing));

        assert!(matches!(
            parse(indoc! {"
                ---
                name: demo
            "}),
            Err(FrontmatterError::Malformed(_))
        ));
        assert!(matches!(
            parse(indoc! {"
                ---
                : value
                ---
            "}),
            Err(FrontmatterError::Malformed(_))
        ));
        assert!(matches!(
            parse(indoc! {"
                ---
                not-a-pair
                ---
            "}),
            Err(FrontmatterError::Malformed(_))
        ));
        assert!(matches!(
            parse(indoc! {"
                ---
                name: \"unclosed
                description: ok
                ---
            "}),
            Err(FrontmatterError::Malformed(_))
        ));
        assert!(matches!(
            parse(indoc! {"
                ---
                name: 'unclosed
                description: ok
                ---
            "}),
            Err(FrontmatterError::Malformed(_))
        ));
    }
}
