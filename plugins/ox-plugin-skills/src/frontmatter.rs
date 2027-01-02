//! YAML frontmatter parser for `SKILL.md` documents.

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

/// Parses a leading `---` YAML frontmatter block, extracting only entries whose keys appear in
/// `known_keys` and returning the skipped unknown key names in document order.
pub fn parse_for_keys<'a>(
    content: &'a str,
    known_keys: &[&str],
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

                if !known_keys.contains(&key.as_str()) {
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
