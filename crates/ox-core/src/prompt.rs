//! Composable named system prompt sections and declarative overrides.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned while loading declarative prompt section overrides.
#[derive(Debug, Error)]
pub enum PromptError {
    /// Failed to read the override directory.
    #[error("failed to read prompt override directory {path}: {source}")]
    ReadDir {
        /// Directory path that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Failed to read an individual section override file.
    #[error("failed to read prompt override file {path}: {source}")]
    ReadFile {
        /// File path that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
}

/// A single named section within a system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSection {
    /// Stable section identifier (for example `identity`, `tools`, `skills`, `instructions`).
    pub name: String,
    /// Markdown or plain-text body rendered for this section.
    pub content: String,
}

impl PromptSection {
    /// Constructs a named prompt section.
    pub fn new(name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            content: content.into(),
        }
    }
}

/// Declarative mutation applied to an existing named [`PromptSection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SectionOverride {
    /// Replace the section body with new content.
    Replace(String),
    /// Append content after the existing section body.
    Append(String),
    /// Prepend content before the existing section body.
    Prepend(String),
    /// Remove the section from the rendered prompt.
    Remove,
}

/// Ordered builder for assembling a system prompt from named sections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemPromptBuilder {
    sections: Vec<PromptSection>,
}

impl SystemPromptBuilder {
    /// Creates an empty system prompt builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a named section, or replaces its content in place if the name already exists.
    #[must_use]
    pub fn with_section(mut self, name: impl Into<String>, content: impl Into<String>) -> Self {
        self.add_section(PromptSection::new(name, content));
        self
    }

    /// Adds a [`PromptSection`], or replaces its content in place if its name already exists.
    pub fn add_section(&mut self, section: PromptSection) {
        if let Some(existing) = self.sections.iter_mut().find(|s| s.name == section.name) {
            existing.content = section.content;
        } else {
            self.sections.push(section);
        }
    }

    /// Adds every section from `sections`, replacing matching names in place.
    pub fn extend_sections(&mut self, sections: impl IntoIterator<Item = PromptSection>) {
        for section in sections {
            self.add_section(section);
        }
    }

    /// Returns all currently registered sections in render order.
    pub fn sections(&self) -> &[PromptSection] {
        &self.sections
    }

    /// Looks up a registered section by name.
    pub fn get_section(&self, name: &str) -> Option<&PromptSection> {
        self.sections.iter().find(|s| s.name == name)
    }

    /// Applies `section_override` to the section matching `name`.
    ///
    /// Returns `true` when a matching section was found and updated, or `false` when no section
    /// with that name exists.
    pub fn apply_override(&mut self, name: &str, section_override: SectionOverride) -> bool {
        let Some(index) = self.sections.iter().position(|s| s.name == name) else {
            return false;
        };

        match section_override {
            SectionOverride::Replace(content) => {
                self.sections[index].content = content;
            }

            SectionOverride::Append(addition) => {
                let existing = &mut self.sections[index].content;
                if existing.trim().is_empty() {
                    *existing = addition;
                } else if !addition.trim().is_empty() {
                    *existing = format!("{}\n\n{}", existing.trim_end(), addition.trim_start());
                }
            }

            SectionOverride::Prepend(prefix) => {
                let existing = &mut self.sections[index].content;
                if existing.trim().is_empty() {
                    *existing = prefix;
                } else if !prefix.trim().is_empty() {
                    *existing = format!("{}\n\n{}", prefix.trim_end(), existing.trim_start());
                }
            }

            SectionOverride::Remove => {
                self.sections.remove(index);
            }
        }

        true
    }

    /// Applies declarative `<section-name>.md` overrides from `dir`.
    ///
    /// Behavior:
    ///
    /// - Missing directories are ignored and return `Ok(0)`.
    /// - Non-`.md` files and subdirectories are skipped.
    /// - Files whose trimmed content is empty remove the matching section.
    /// - Non-empty files replace the matching section body after rendering template placeholders
    ///   with `{{default}}` bound to the existing section content.
    /// - Files whose stem does not match a registered section are ignored.
    ///
    /// Returns the number of registered sections updated.
    pub fn apply_overrides_from_dir(
        &mut self,
        dir: impl AsRef<Path>,
    ) -> Result<usize, PromptError> {
        self.apply_overrides_from_dir_with_vars(dir, &[])
    }

    /// Applies declarative `<section-name>.md` overrides from `dir`, rendering each non-empty
    /// override with `{{default}}` bound to the existing section content alongside `vars`.
    ///
    /// Returns the number of registered sections updated.
    pub fn apply_overrides_from_dir_with_vars(
        &mut self,
        dir: impl AsRef<Path>,
        vars: &[(&str, &str)],
    ) -> Result<usize, PromptError> {
        let dir = dir.as_ref();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,

            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(0),

            Err(source) => {
                return Err(PromptError::ReadDir {
                    path: dir.to_path_buf(),
                    source,
                });
            }
        };

        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| PromptError::ReadDir {
                path: dir.to_path_buf(),
                source,
            })?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md") {
                paths.push(path);
            }
        }
        paths.sort();

        let mut applied = 0;
        for path in paths {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let content = fs::read_to_string(&path).map_err(|source| PromptError::ReadFile {
                path: path.clone(),
                source,
            })?;
            let section_override = if content.trim().is_empty() {
                SectionOverride::Remove
            } else if let Some(existing) = self.get_section(name) {
                let mut render_vars = Vec::with_capacity(vars.len() + 1);
                render_vars.push(("default", existing.content.as_str()));
                render_vars.extend_from_slice(vars);
                SectionOverride::Replace(render_template(&content, &render_vars))
            } else {
                SectionOverride::Replace(content)
            };
            if self.apply_override(name, section_override) {
                applied += 1;
            }
        }

        Ok(applied)
    }

    /// Renders all non-empty sections in order, separated by blank lines.
    pub fn render(&self) -> String {
        self.sections
            .iter()
            .map(|section| section.content.trim())
            .filter(|content| !content.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Renders `{{name}}` placeholders in `template` using a single-pass scanner.
///
/// Valid placeholder names match `[a-z0-9_]+` with optional ASCII spaces inside the braces.
/// Escaped placeholders (`\{{name}}`) emit literal `{{name}}` without the leading backslash.
/// Matching variables from `vars` are substituted directly without re-scanning their values, while
/// unknown or invalid placeholders are preserved verbatim.
pub fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut i = 0;

    while i < template.len() {
        let rest = &template[i..];

        if let Some(after_escape) = rest.strip_prefix(r"\{{")
            && let Some((_, consumed)) = parse_placeholder(after_escape)
        {
            out.push_str(&rest[1..3 + consumed]);
            i += 3 + consumed;
            continue;
        }

        if let Some(after_open) = rest.strip_prefix("{{")
            && let Some((name, consumed)) = parse_placeholder(after_open)
        {
            if let Some((_, value)) = vars.iter().find(|(key, _)| *key == name) {
                out.push_str(value);
            } else {
                out.push_str(&rest[..2 + consumed]);
            }
            i += 2 + consumed;
            continue;
        }

        let ch = rest
            .chars()
            .next()
            .expect("i is strictly less than template.len()");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_placeholder(rest: &str) -> Option<(&str, usize)> {
    let close = rest.find("}}")?;
    let inner = &rest[..close];
    let name = inner.trim_matches(' ');
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    Some((name, close + 2))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn prompt_section_new_sets_fields() {
        let section = PromptSection::new("identity", "You are ox.");
        assert_eq!(section.name, "identity");
        assert_eq!(section.content, "You are ox.");
    }

    #[test]
    fn with_section_preserves_order_and_replaces_duplicates_in_place() {
        let builder = SystemPromptBuilder::new()
            .with_section("identity", "v1")
            .with_section("tools", "bash")
            .with_section("identity", "v2");

        assert_eq!(builder.sections().len(), 2);
        assert_eq!(builder.sections()[0], PromptSection::new("identity", "v2"));
        assert_eq!(builder.sections()[1], PromptSection::new("tools", "bash"));
        assert_eq!(
            builder.get_section("tools"),
            Some(&PromptSection::new("tools", "bash"))
        );
        assert_eq!(builder.get_section("missing"), None);
    }

    #[test]
    fn apply_override_supports_replace_append_prepend_and_remove() {
        let mut builder = SystemPromptBuilder::new()
            .with_section("identity", "Base identity.")
            .with_section("tools", "Tool list.")
            .with_section("skills", "")
            .with_section("instructions", "Follow conventions.");

        assert!(builder.apply_override(
            "identity",
            SectionOverride::Replace("Custom identity.".into()),
        ));
        assert!(builder.apply_override("tools", SectionOverride::Append("Extra tool.".into())));
        assert!(builder.apply_override("skills", SectionOverride::Append("Added skill.".into())));
        assert!(builder.apply_override(
            "instructions",
            SectionOverride::Prepend("Priority rule.".into()),
        ));
        assert!(builder.apply_override("skills", SectionOverride::Remove));
        assert!(!builder.apply_override("unknown", SectionOverride::Remove));

        let expected = indoc! {"
            Custom identity.

            Tool list.

            Extra tool.

            Priority rule.

            Follow conventions.
        "}
        .trim_end();

        assert_eq!(builder.render(), expected);
    }

    #[test]
    fn apply_override_prepend_on_empty_and_blank_additions() {
        let mut builder = SystemPromptBuilder::new()
            .with_section("empty", "   ")
            .with_section("keep", "Original.");

        assert!(builder.apply_override("empty", SectionOverride::Prepend("Filled.".into())));
        assert!(builder.apply_override("keep", SectionOverride::Append("   ".into())));
        assert!(builder.apply_override("keep", SectionOverride::Prepend("\n".into())));

        assert_eq!(builder.get_section("empty").unwrap().content, "Filled.");
        assert_eq!(builder.get_section("keep").unwrap().content, "Original.");
    }

    #[test]
    fn apply_overrides_from_dir_loads_markdown_files_and_skips_unknowns() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("identity.md"), "Project identity.\n").unwrap();
        fs::write(dir.path().join("tools.md"), "   \n").unwrap();
        fs::write(dir.path().join("unknown.md"), "Ignored.").unwrap();
        fs::write(dir.path().join("notes.txt"), "Not markdown.").unwrap();
        fs::create_dir(dir.path().join("nested.md")).unwrap();

        let mut builder = SystemPromptBuilder::new()
            .with_section("identity", "Default identity.")
            .with_section("tools", "Default tools.")
            .with_section("instructions", "Default instructions.");

        let applied = builder.apply_overrides_from_dir(dir.path()).unwrap();
        assert_eq!(applied, 2);

        let expected = indoc! {"
            Project identity.

            Default instructions.
        "}
        .trim_end();

        assert_eq!(builder.render(), expected);
    }

    #[test]
    fn apply_overrides_from_dir_handles_missing_dir_and_read_errors() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist");

        let mut builder = SystemPromptBuilder::new().with_section("identity", "Default.");
        assert_eq!(builder.apply_overrides_from_dir(&missing).unwrap(), 0);

        // Passing a regular file as the directory triggers ReadDir
        let file_path = dir.path().join("not-a-dir");
        fs::write(&file_path, "x").unwrap();
        let err = builder.apply_overrides_from_dir(&file_path).unwrap_err();
        assert!(matches!(err, PromptError::ReadDir { .. }));

        // Invalid UTF-8 in a markdown file triggers ReadFile
        let bad_dir = TempDir::new().unwrap();
        fs::write(bad_dir.path().join("identity.md"), [0xff, 0xfe]).unwrap();
        let err = builder
            .apply_overrides_from_dir(bad_dir.path())
            .unwrap_err();
        assert!(matches!(err, PromptError::ReadFile { .. }));
    }

    #[test]
    fn render_skips_blank_sections_and_trims_outer_whitespace() {
        let builder = SystemPromptBuilder::new()
            .with_section("identity", "\n  You are ox.  \n")
            .with_section("empty", "   \n\t  ")
            .with_section("instructions", "Be concise.\n");

        let expected = indoc! {"
            You are ox.

            Be concise.
        "}
        .trim_end();

        assert_eq!(builder.render(), expected);
    }

    #[test]
    fn add_section_and_extend_sections_compose_with_dir_overrides() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("plugin_ctx.md"),
            "Overridden plugin context.\n",
        )
        .unwrap();

        let mut builder = SystemPromptBuilder::new().with_section("identity", "Base identity.");
        builder.add_section(PromptSection::new("plugin_ctx", "Initial plugin context."));
        builder.extend_sections([
            PromptSection::new("identity", "Replaced identity."),
            PromptSection::new("extra", "Extra section."),
        ]);

        assert_eq!(
            builder.sections(),
            &[
                PromptSection::new("identity", "Replaced identity."),
                PromptSection::new("plugin_ctx", "Initial plugin context."),
                PromptSection::new("extra", "Extra section."),
            ]
        );

        let applied = builder.apply_overrides_from_dir(dir.path()).unwrap();
        assert_eq!(applied, 1);

        let expected = indoc! {"
            Replaced identity.

            Overridden plugin context.

            Extra section.
        "}
        .trim_end();

        assert_eq!(builder.render(), expected);
    }

    #[test]
    fn render_template_substitutes_known_placeholders_and_preserves_unknown_or_invalid() {
        let rendered = render_template(
            "cwd={{cwd}}, spaced={{  model  }}, unknown={{unknown}}, dotted={{ matrix.os }}, upper={{UPPER}}, unclosed={{x",
            &[("cwd", "/repo"), ("model", "claude-sonnet")],
        );

        assert_eq!(
            rendered,
            "cwd=/repo, spaced=claude-sonnet, unknown={{unknown}}, dotted={{ matrix.os }}, upper={{UPPER}}, unclosed={{x"
        );
    }

    #[test]
    fn render_template_handles_escaping_and_non_recursive_values() {
        let rendered = render_template(
            r"escaped=\{{cwd}}, spaced=\{{ model }}, invalid_esc=\{{UPPER}}, nonrec={{default}}",
            &[("default", "keep {{cwd}} literal"), ("cwd", "/repo")],
        );

        assert_eq!(
            rendered,
            r"escaped={{cwd}}, spaced={{ model }}, invalid_esc=\{{UPPER}}, nonrec=keep {{cwd}} literal"
        );
    }

    #[test]
    fn apply_overrides_from_dir_with_vars_renders_default_and_extra_vars() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("instructions.md"),
            indoc! {"
                {{default}}

                Workspace: {{cwd}}
                Model: {{model}}
            "}
            .trim_end(),
        )
        .unwrap();

        let mut builder = SystemPromptBuilder::new().with_section("instructions", "Base rules.");
        let applied = builder
            .apply_overrides_from_dir_with_vars(
                dir.path(),
                &[("cwd", "/work/app"), ("model", "ox-model")],
            )
            .unwrap();

        assert_eq!(applied, 1);
        assert_eq!(
            builder.render(),
            indoc! {"
                Base rules.

                Workspace: /work/app
                Model: ox-model
            "}
            .trim_end()
        );
    }
}
