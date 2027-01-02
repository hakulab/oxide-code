//! Composable named system prompt sections and declarative overrides.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ox_sys::fs as ox_fs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::compaction::estimate_text_tokens;
use crate::message::ToolSpec;

pub use ox_protocol::plugin::PromptSection;
pub use ox_protocol::session::PromptTokenBreakdown;

/// Filename searched for instruction documents at package, config, and workspace roots.
pub const AGENTS_FILENAME: &str = "AGENTS.md";

/// Errors returned while loading declarative prompt section overrides or instruction files.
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

    /// Failed to read a prompt override or instruction file.
    #[error("failed to read prompt file {path}: {source}")]
    ReadFile {
        /// File path that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
}

/// Declarative mutation applied to an existing named [`PromptSection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SectionOverride {
    /// Replace the section body with new content.
    Replace(String),
    /// Prepend content before the existing section body.
    Prepend(String),
    /// Append content after the existing section body.
    Append(String),
    /// Remove the section from the rendered prompt.
    Remove,
}

/// Result of applying declarative `<section-name>.md` prompt overrides with per-file fault
/// isolation.
#[derive(Debug, Default)]
pub struct PromptOverridesResult {
    /// Number of sections updated, removed, or registered.
    pub applied: usize,
    /// Per-directory or per-file errors recorded without aborting valid siblings.
    pub errors: Vec<PromptError>,
}

/// Ordered builder for assembling a system prompt from named sections.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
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

    /// Inserts a [`PromptSection`] right after `after_name` (or at the front when `after_name` is
    /// absent), replacing its content in place if a section with the same name already exists.
    pub fn insert_section_after(&mut self, after_name: &str, section: PromptSection) {
        if let Some(existing) = self.sections.iter_mut().find(|s| s.name == section.name) {
            existing.content = section.content;
        } else if let Some(idx) = self.sections.iter().position(|s| s.name == after_name) {
            self.sections.insert(idx + 1, section);
        } else {
            self.sections.insert(0, section);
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

            SectionOverride::Prepend(prefix) => {
                let existing = &mut self.sections[index].content;
                if existing.trim().is_empty() {
                    *existing = prefix;
                } else if !prefix.trim().is_empty() {
                    *existing = format!("{}\n\n{}", prefix.trim_end(), existing.trim_start());
                }
            }

            SectionOverride::Append(addition) => {
                let existing = &mut self.sections[index].content;
                if existing.trim().is_empty() {
                    *existing = addition;
                } else if !addition.trim().is_empty() {
                    *existing = format!("{}\n\n{}", existing.trim_end(), addition.trim_start());
                }
            }

            SectionOverride::Remove => {
                self.sections.remove(index);
            }
        }

        true
    }

    /// Applies declarative `<section-name>.md` overrides from `dir` with per-file fault isolation.
    ///
    /// Behavior:
    ///
    /// - Missing directories are ignored and return `0` applied overrides.
    /// - Non-`.md` files and subdirectories are skipped.
    /// - Files whose trimmed content is empty remove the matching registered section, or are
    ///   skipped when no section with that name exists.
    /// - Non-empty files replace a matching section body after rendering template placeholders
    ///   with `{{default}}` bound to the existing section content alongside `vars`.
    /// - Non-empty files whose stem does not match a registered section register a new section
    ///   with `{{default}}` bound to `""` alongside `vars`.
    /// - Unreadable or non-UTF-8 `.md` files are recorded in [`PromptOverridesResult::errors`]
    ///   while valid sibling overrides in the same directory continue applying.
    pub fn apply_overrides_from_dir_fault_isolated(
        &mut self,
        dir: impl AsRef<Path>,
        vars: &[(&str, &str)],
    ) -> PromptOverridesResult {
        let dir = dir.as_ref();
        let paths = match ox_fs::list_files_with_extension(dir, "md") {
            Ok(paths) => paths,
            Err(source) => {
                return PromptOverridesResult {
                    applied: 0,
                    errors: vec![PromptError::ReadDir {
                        path: dir.to_path_buf(),
                        source,
                    }],
                };
            }
        };

        let mut applied = 0;
        let mut errors = Vec::new();
        for path in paths {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            match crate::read_regular_to_string(&path) {
                Ok(content) => {
                    if self.apply_override_file(name, &content, vars) {
                        applied += 1;
                    }
                }
                Err(source) => errors.push(PromptError::ReadFile { path, source }),
            }
        }

        PromptOverridesResult { applied, errors }
    }

    fn apply_override_file(&mut self, name: &str, content: &str, vars: &[(&str, &str)]) -> bool {
        if content.trim().is_empty() {
            self.apply_override(name, SectionOverride::Remove)
        } else {
            let existing_content = self.get_section(name).map_or("", |s| s.content.as_str());
            let mut render_vars = Vec::with_capacity(vars.len() + 1);
            render_vars.push(("default", existing_content));
            render_vars.extend_from_slice(vars);
            self.add_section(PromptSection::new(
                name,
                render_template(content, &render_vars),
            ));
            true
        }
    }

    /// Filters registered sections using an optional `allowlist` and a `denylist`.
    ///
    /// When `allowlist` is `Some(names)`, only sections whose names appear in `names` are kept.
    /// Any section whose name appears in `denylist` is then removed.
    pub fn filter_sections(&mut self, allowlist: Option<&[String]>, denylist: &[String]) {
        if let Some(allowed) = allowlist {
            self.sections
                .retain(|section| allowed.iter().any(|name| name == &section.name));
        }
        if !denylist.is_empty() {
            self.sections
                .retain(|section| !denylist.iter().any(|name| name == &section.name));
        }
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

    /// Computes a per-source estimated token breakdown across all non-empty sections.
    pub fn token_breakdown(&self) -> PromptTokenBreakdown {
        let mut breakdown = PromptTokenBreakdown::default();

        for section in &self.sections {
            let trimmed = section.content.trim();
            if trimmed.is_empty() {
                continue;
            }
            let tokens = estimate_text_tokens(trimmed);
            match section.name.as_str() {
                "skills" => {
                    breakdown.skills_tokens = breakdown.skills_tokens.saturating_add(tokens);
                }
                "mcp" | "tools" => {
                    breakdown.mcp_index_tokens = breakdown.mcp_index_tokens.saturating_add(tokens);
                }
                name if name.starts_with("mcp_") => {
                    breakdown.mcp_index_tokens = breakdown.mcp_index_tokens.saturating_add(tokens);
                }
                _ => {
                    breakdown.instructions_tokens =
                        breakdown.instructions_tokens.saturating_add(tokens);
                }
            }
        }

        breakdown.total_tokens = breakdown
            .instructions_tokens
            .saturating_add(breakdown.skills_tokens)
            .saturating_add(breakdown.mcp_index_tokens);
        breakdown
    }
}

/// Result of loading ordered `AGENTS.md` instruction files with per-file fault isolation.
#[derive(Debug, Default)]
pub struct LoadedInstructions {
    /// Trimmed, non-empty instruction bodies joined with `\n\n`, or `None` when empty.
    pub content: Option<String>,
    /// Ordered paths of instruction files that contributed non-empty content.
    pub loaded_paths: Vec<PathBuf>,
    /// Per-file read errors recorded while skipping unreadable or non-UTF-8 files.
    pub errors: Vec<PromptError>,
}

/// Loads and concatenates instruction files from `paths` in order.
///
/// Missing (`NotFound`) and whitespace-only files are skipped. Duplicate canonical paths are
/// included once (first-seen wins), and dangling symlinks or unreadable / non-UTF-8 files record a
/// [`PromptError::ReadFile`] in [`LoadedInstructions::errors`] without aborting siblings.
pub fn load_instructions(paths: &[PathBuf]) -> LoadedInstructions {
    let mut seen = BTreeSet::new();
    let mut parts = Vec::new();
    let mut loaded_paths = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        match crate::canonicalize_if_present(path) {
            Ok(Some(canonical)) => {
                if !seen.insert(canonical) {
                    continue;
                }
            }
            Ok(None) => continue,
            Err(source) => {
                errors.push(PromptError::ReadFile {
                    path: path.clone(),
                    source,
                });
                continue;
            }
        }

        match crate::read_regular_to_string(path) {
            Ok(raw) => {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                    loaded_paths.push(path.clone());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => errors.push(PromptError::ReadFile {
                path: path.clone(),
                source,
            }),
        }
    }

    let content = (!parts.is_empty()).then(|| parts.join("\n\n"));
    LoadedInstructions {
        content,
        loaded_paths,
        errors,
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

/// Returns `true` when switching prompt configuration mid-conversation invalidates a provider's
/// prompt-prefix cache (non-empty history combined with a changed rendered `system` prompt or
/// effective `tools` set).
#[must_use]
pub fn prompt_prefix_cache_invalidated(
    has_history: bool,
    before_system: Option<&str>,
    after_system: Option<&str>,
    before_tools: &[ToolSpec],
    after_tools: &[ToolSpec],
) -> bool {
    has_history && (before_system != after_system || before_tools != after_tools)
}

#[cfg(test)]
mod tests;
