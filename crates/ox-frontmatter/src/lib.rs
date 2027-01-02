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
    /// Flat string-to-string mapping fields parsed for explicitly allowed map keys.
    pub maps: BTreeMap<String, BTreeMap<String, String>>,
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

    /// Returns the flat string-to-string mapping for `key`, if present.
    pub fn get_map(&self, key: &str) -> Option<&BTreeMap<String, String>> {
        self.maps.get(key)
    }

    /// Returns trimmed non-empty string items for `key` from either a YAML sequence or a
    /// comma-separated scalar, or `None` when `key` is absent.
    pub fn get_string_list(&self, key: &str) -> Option<Vec<String>> {
        if let Some(items) = self.get_list(key) {
            let list = items
                .iter()
                .map(|item| item.trim())
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect();
            return Some(list);
        }

        self.fields.get(key).map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
    }

    /// Returns the first sequence-valued key not present in `allowed_list_keys`, if any.
    pub fn first_unexpected_list_key(&self, allowed_list_keys: &[&str]) -> Option<&str> {
        self.lists
            .keys()
            .map(String::as_str)
            .find(|key| !allowed_list_keys.contains(key))
    }
}

/// Parses a leading `---` YAML frontmatter block and returns its fields and remaining body.
///
/// Extracts the YAML document between the opening `---` line and the closing `---` or `...` line,
/// then parses it with YAML 1.2 (`saphyr`). Top-level mapping entries must have string keys
/// and scalar or scalar-sequence values.
pub fn parse(content: &str) -> Result<Frontmatter<'_>, FrontmatterError> {
    let (frontmatter, _) = parse_inner(content, None, &[])?;
    Ok(frontmatter)
}

/// Parses a leading `---` YAML frontmatter block, extracting only entries whose keys appear in
/// `known_keys` and returning the skipped unknown key names in document order.
///
/// Unknown top-level keys are recorded without validating their YAML values, so nested mappings or
/// sequences used by other tools do not fail parsing. Known keys still require scalar or
/// scalar-sequence values.
pub fn parse_for_keys<'a>(
    content: &'a str,
    known_keys: &[&str],
) -> Result<(Frontmatter<'a>, Vec<String>), FrontmatterError> {
    parse_inner(content, Some(known_keys), &[])
}

/// Parses a leading `---` YAML frontmatter block like [`parse_for_keys`], while also permitting
/// flat string-to-string YAML mappings for keys listed in `map_keys`.
pub fn parse_for_keys_with_maps<'a>(
    content: &'a str,
    known_keys: &[&str],
    map_keys: &[&str],
) -> Result<(Frontmatter<'a>, Vec<String>), FrontmatterError> {
    parse_inner(content, Some(known_keys), map_keys)
}

fn parse_inner<'a>(
    content: &'a str,
    known_keys: Option<&[&str]>,
    map_keys: &[&str],
) -> Result<(Frontmatter<'a>, Vec<String>), FrontmatterError> {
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
    let mut maps = BTreeMap::new();
    let mut unknown_keys = Vec::new();

    match docs.next() {
        None => {}

        Some(Yaml::Mapping(map)) => {
            for (raw_key, raw_value) in map {
                let key = match raw_key {
                    Yaml::Value(Scalar::String(key)) if !key.trim().is_empty() => key.into_owned(),
                    _ => {
                        return Err(FrontmatterError::Malformed(
                            "frontmatter keys must be non-empty strings".into(),
                        ));
                    }
                };

                if let Some(known) = known_keys
                    && !known.contains(&key.as_str())
                {
                    unknown_keys.push(key);
                    continue;
                }

                match raw_value {
                    Yaml::Sequence(items) => {
                        let values = items
                            .into_iter()
                            .map(yaml_scalar_to_string)
                            .collect::<Result<Vec<_>, _>>()?;
                        lists.insert(key, values);
                    }
                    Yaml::Mapping(nested) if map_keys.contains(&key.as_str()) => {
                        let mut entries = BTreeMap::new();
                        for (nested_key, nested_value) in nested {
                            let entry_key = match nested_key {
                                Yaml::Value(Scalar::String(k)) if !k.trim().is_empty() => {
                                    k.trim().to_owned()
                                }
                                _ => {
                                    return Err(FrontmatterError::Malformed(format!(
                                        "frontmatter map `{key}` keys must be non-empty strings"
                                    )));
                                }
                            };
                            let entry_value = yaml_scalar_to_string(nested_value)?;
                            entries.insert(entry_key, entry_value);
                        }
                        maps.insert(key, entries);
                    }
                    other => {
                        let value = yaml_scalar_to_string(other)?;
                        fields.insert(key, value);
                    }
                }
            }
        }

        Some(_) => {
            return Err(FrontmatterError::Malformed(
                "frontmatter root must be a YAML mapping".into(),
            ));
        }
    }

    Ok((
        Frontmatter {
            fields,
            lists,
            maps,
            body,
        },
        unknown_keys,
    ))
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
    fn parse_extracts_scalars_lists_and_body() {
        let doc = indoc! {r#"
            ---
            # Comment inside frontmatter
            name: rust
            enabled: true
            count: 42
            ratio: 1.5
            empty_scalar:
            on-files:
              - "*.rs"
              - Cargo.toml
              -
            flow_items: [edit, write]
            ---

            # Rust

            Follow clippy.
        "#};

        let parsed = parse(doc).expect("parse frontmatter");
        assert_eq!(parsed.get("name"), Some("rust"));
        assert_eq!(parsed.get("enabled"), Some("true"));
        assert_eq!(parsed.get("count"), Some("42"));
        assert_eq!(parsed.get("ratio"), Some("1.5"));
        assert_eq!(parsed.get("empty_scalar"), None);
        assert_eq!(parsed.get("missing"), None);
        assert_eq!(
            parsed.get_list("on-files"),
            Some(&["*.rs".to_owned(), "Cargo.toml".to_owned(), String::new()][..])
        );
        assert_eq!(
            parsed.get_list("flow_items"),
            Some(&["edit".to_owned(), "write".to_owned()][..])
        );
        assert_eq!(
            parsed.get_string_list("on-files"),
            Some(vec!["*.rs".to_owned(), "Cargo.toml".to_owned()])
        );
        assert_eq!(parsed.get_string_list("missing"), None);
        assert_eq!(parsed.get_string_list("empty_scalar"), Some(Vec::new()));
        let csv_parsed = parse(indoc! {r#"
            ---
            tools: read, , edit
            empty_str: ""
            ---
        "#})
        .expect("parse csv scalar");
        assert_eq!(
            csv_parsed.get_string_list("tools"),
            Some(vec!["read".to_owned(), "edit".to_owned()])
        );
        assert_eq!(csv_parsed.get_string_list("empty_str"), Some(Vec::new()));
        assert_eq!(
            parsed.body,
            indoc! {"
                # Rust

                Follow clippy.
            "}
        );
    }

    #[test]
    fn parse_handles_crlf_ellipsis_and_empty_blocks() {
        let crlf = "---\r\nname: demo\r\n---\r\n\r\nBody\r\n";
        let parsed = parse(crlf).expect("parse crlf");
        assert_eq!(parsed.get("name"), Some("demo"));
        assert_eq!(parsed.body, "Body\r\n");

        let ellipsis = indoc! {"
            ---
            name: demo
            ...

            Body after ellipsis.
        "};
        let parsed = parse(ellipsis).expect("parse ellipsis delimiter");
        assert_eq!(parsed.get("name"), Some("demo"));
        assert_eq!(parsed.body, "Body after ellipsis.\n");

        let empty = parse(indoc! {"
            ---
            ---
            Body
        "})
        .expect("parse empty frontmatter");
        assert!(empty.fields.is_empty());
        assert!(empty.lists.is_empty());
        assert_eq!(empty.body, "Body\n");

        let comment_only = parse(indoc! {"
            ---
            # only a comment
            ...
            Body
        "})
        .expect("parse comment-only");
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
            "non-mapping root",
            indoc! {"
                ---
                - item
                ---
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
            "non-string key",
            indoc! {"
                ---
                123: value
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
    fn parse_for_keys_skips_unknown_scalar_and_nested_yaml_keys() {
        let doc = indoc! {"
            ---
            name: reviewer
            color: cyan
            tools:
              - read
              - grep
            hooks:
              PreToolUse:
                - matcher: Bash
                  command: echo check
            mcpServers:
              docs:
                command: npx
                args:
                  - -y
                  - mcp-docs
            matrix:
              - [1, 2]
            ---

            Review carefully.
        "};

        let (parsed, unknown) = parse_for_keys(doc, &["name", "tools"]).expect("parse known keys");

        assert_eq!(parsed.get("name"), Some("reviewer"));
        assert_eq!(parsed.get("color"), None);
        assert_eq!(
            parsed.get_string_list("tools"),
            Some(vec!["read".to_owned(), "grep".to_owned()])
        );
        assert_eq!(parsed.body, "Review carefully.\n");
        assert_eq!(
            unknown,
            vec![
                "color".to_owned(),
                "hooks".to_owned(),
                "mcpServers".to_owned(),
                "matrix".to_owned(),
            ]
        );
    }

    #[test]
    fn parse_for_keys_rejects_invalid_values_on_known_keys() {
        let cases = [
            (
                "nested mapping on known key",
                indoc! {"
                    ---
                    model:
                      name: fast
                    ---
                "},
            ),
            (
                "nested sequence on known key",
                indoc! {"
                    ---
                    tools:
                      - [read, grep]
                    ---
                "},
            ),
            (
                "tagged value on known key",
                indoc! {"
                    ---
                    model: !custom fast
                    ---
                "},
            ),
        ];

        for (label, doc) in cases {
            assert!(
                matches!(
                    parse_for_keys(doc, &["model", "tools"]),
                    Err(FrontmatterError::Malformed(_))
                ),
                "case `{label}`"
            );
        }
    }

    #[test]
    fn parse_for_keys_with_maps_extracts_flat_maps_and_rejects_invalid_entries() {
        let doc = indoc! {"
            ---
            name: writing
            model_roles:
              mini: fast-model
              flagship: smart-model
            ignored_map:
              nested:
                deep: value
            ---
            Body text.
        "};
        let (parsed, unknown) =
            parse_for_keys_with_maps(doc, &["name", "model_roles"], &["model_roles"])
                .expect("parse flat map");

        assert_eq!(parsed.get("name"), Some("writing"));
        assert_eq!(
            parsed.get_map("model_roles"),
            Some(&BTreeMap::from([
                ("flagship".to_owned(), "smart-model".to_owned()),
                ("mini".to_owned(), "fast-model".to_owned()),
            ]))
        );
        assert_eq!(parsed.get_map("missing"), None);
        assert_eq!(unknown, vec!["ignored_map".to_owned()]);
        assert_eq!(parsed.body, "Body text.\n");

        let invalid_cases = [
            (
                "map on non-map known key",
                indoc! {"
                    ---
                    name:
                      a: b
                    ---
                "},
            ),
            (
                "empty nested map key",
                indoc! {r#"
                    ---
                    model_roles:
                      "   ": fast
                    ---
                "#},
            ),
            (
                "non-string nested map key",
                indoc! {"
                    ---
                    model_roles:
                      123: fast
                    ---
                "},
            ),
            (
                "nested mapping inside map value",
                indoc! {"
                    ---
                    model_roles:
                      mini:
                        inner: fast
                    ---
                "},
            ),
            (
                "sequence inside map value",
                indoc! {"
                    ---
                    model_roles:
                      mini: [a, b]
                    ---
                "},
            ),
        ];

        for (label, bad_doc) in invalid_cases {
            assert!(
                matches!(
                    parse_for_keys_with_maps(bad_doc, &["name", "model_roles"], &["model_roles"]),
                    Err(FrontmatterError::Malformed(_))
                ),
                "case `{label}`"
            );
        }
    }
}
