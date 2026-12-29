//! Skill discovery (`SKILL.md`), frontmatter parsing, and on-demand loading.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use indoc::formatdoc;
use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, truncate_display_text,
};
use ox_sys::xdg;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::frontmatter::{self, FrontmatterError};
use crate::hooks::glob_matches;
use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Filename searched inside each skill directory.
pub const SKILL_FILENAME: &str = "SKILL.md";

/// Built-in tool name registered by [`LoadSkillTool`].
pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";

/// Formats a `<skill name="...">` XML block wrapping `body`.
#[must_use]
pub fn format_skill_block(name: &str, body: &str) -> String {
    let name = crate::escape_xml_attr(name);
    formatdoc! {r#"
        <skill name="{name}">
        {body}
        </skill>"#
    }
}

/// Formats a user-invoked skill prompt with trimmed [`format_skill_block`] and optional `args`.
#[must_use]
pub fn format_skill_prompt(name: &str, body: &str, args: &str) -> String {
    let block = format_skill_block(name, body.trim());
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

/// Errors produced while parsing or loading a skill.
#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    /// Failed to read or traverse a skill root directory.
    #[error("failed to read skill directory {path}: {source}")]
    ReadDir {
        /// Path to the unreadable skill root directory.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Underlying filesystem I/O error.
    #[error("failed to read skill file {path}: {source}")]
    Io {
        /// Path to the unreadable skill file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Skill file did not begin with a `---` YAML frontmatter block.
    #[error("missing YAML frontmatter in {path}")]
    MissingFrontmatter {
        /// Path to the skill file.
        path: PathBuf,
    },

    /// Skill frontmatter was unclosed or malformed.
    #[error("malformed YAML frontmatter in {path}: {reason}")]
    MalformedFrontmatter {
        /// Path to the skill file.
        path: PathBuf,
        /// Description of the parse failure.
        reason: String,
    },

    /// Required frontmatter field was missing or empty.
    #[error("missing required frontmatter field `{field}` in {path}")]
    MissingField {
        /// Path to the skill file.
        path: PathBuf,
        /// Name of the missing field.
        field: &'static str,
    },

    /// Requested skill name was not found in the registry.
    #[error("unknown skill: {0}")]
    NotFound(String),
}

/// Controls when a skill's instructions are injected into an agent session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SkillActivation {
    /// Loaded on demand via `load_skill` or when a matcher triggers (default).
    #[default]
    OnDemand,
    /// Injected automatically into the system prompt at session start.
    Always,
}

/// Controls how `on-files` and `on-tools` matchers combine when both are present.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SkillMatchMode {
    /// Both `on-files` and `on-tools` must match (default).
    #[default]
    All,
    /// Either `on-files` or `on-tools` may match.
    Any,
}

/// Metadata for a discovered `SKILL.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Unique skill identifier from frontmatter.
    pub name: String,
    /// Short description shown in the prompt index.
    pub description: String,
    /// Absolute or resolved path to the `SKILL.md` file.
    pub path: PathBuf,
    /// Activation mode controlling automatic session-start injection.
    pub activation: SkillActivation,
    /// Whether the skill can be invoked directly by the user as a `/<name>` slash command.
    pub user_invocable: bool,
    /// File path glob patterns that trigger automatic loading after successful matching tool calls.
    pub on_files: Vec<String>,
    /// Tool name glob patterns that trigger automatic loading after successful matching tool calls.
    pub on_tools: Vec<String>,
    /// Combinator applied when both `on_files` and `on_tools` are non-empty.
    pub on_match: SkillMatchMode,
}

impl Skill {
    /// Returns `true` when any `on_tools` glob matches `tool_name`.
    pub fn matches_tool(&self, tool_name: &str) -> bool {
        self.on_tools
            .iter()
            .any(|pattern| glob_matches(pattern, tool_name))
    }

    /// Returns `true` when any `on_files` glob matches `file_path` or its file name.
    pub fn matches_file(&self, file_path: &str) -> bool {
        let file_name = Path::new(file_path).file_name().and_then(|n| n.to_str());
        self.on_files.iter().any(|pattern| {
            glob_matches(pattern, file_path)
                || (!pattern.contains('/')
                    && file_name.is_some_and(|name| glob_matches(pattern, name)))
        })
    }

    /// Returns `true` when this skill's `on_tools` and `on_files` matchers match `tool_name` and
    /// optional `file_path` according to [`Self::on_match`].
    pub fn matches_tool_call(&self, tool_name: &str, file_path: Option<&str>) -> bool {
        match (!self.on_tools.is_empty(), !self.on_files.is_empty()) {
            (false, false) => false,
            (true, false) => self.matches_tool(tool_name),
            (false, true) => file_path.is_some_and(|path| self.matches_file(path)),
            (true, true) => {
                let tool_ok = self.matches_tool(tool_name);
                let file_ok = file_path.is_some_and(|path| self.matches_file(path));
                match self.on_match {
                    SkillMatchMode::All => tool_ok && file_ok,
                    SkillMatchMode::Any => tool_ok || file_ok,
                }
            }
        }
    }
}

/// Result of discovering skills across roots with per-entry fault isolation.
#[derive(Debug, Default)]
pub struct SkillDiscovery {
    /// Registry containing all valid skills loaded across the search roots.
    pub registry: SkillRegistry,
    /// Per-root and per-entry errors collected without aborting valid siblings.
    pub diagnostics: Vec<SkillError>,
}

/// Registry of discovered skills ordered deterministically by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SkillRegistry {
    skills: BTreeMap<String, Skill>,
}

impl SkillRegistry {
    /// Creates an empty skill registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the default ordered skill search roots for `cwd`.
    ///
    /// Project-local roots precede global roots so local skills win on name collisions:
    ///
    /// 1. `<cwd>/.agents/skills`
    /// 2. `<cwd>/.ox/skills`
    /// 3. `$XDG_CONFIG_HOME/ox/skills`
    /// 4. `~/.config/ox/skills`
    /// 5. `~/.agents/skills`
    pub fn default_roots(cwd: &Path) -> Vec<PathBuf> {
        let xdg = std::env::var_os("XDG_CONFIG_HOME");
        let home = std::env::var_os("HOME");
        default_roots_from_env(cwd, xdg.as_deref(), home.as_deref())
    }

    /// Discovers `*/SKILL.md` files across `roots` in precedence order.
    ///
    /// Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without
    /// aborting discovery. Earlier roots win on name collision.
    pub fn discover(roots: &[PathBuf]) -> Self {
        Self::discover_with_diagnostics(roots).registry
    }

    /// Discovers `*/SKILL.md` files across `roots` in precedence order, returning both the loaded
    /// [`SkillRegistry`] and any per-root or per-entry [`SkillError`] diagnostics.
    ///
    /// Missing roots are skipped silently. Unreadable roots, dangling symlinks, and malformed
    /// `SKILL.md` files emit a `tracing::warn!` event and are recorded in
    /// [`SkillDiscovery::diagnostics`] while valid siblings continue loading.
    pub fn discover_with_diagnostics(roots: &[PathBuf]) -> SkillDiscovery {
        let mut registry = Self::new();
        let mut diagnostics = Vec::new();
        let mut seen_roots = BTreeSet::new();

        for root in roots {
            let canonical = match crate::canonicalize_if_present(root) {
                Ok(Some(canonical)) => canonical,
                Ok(None) => continue,
                Err(source) => {
                    tracing::warn!(
                        path = %root.display(),
                        error = %source,
                        "failed to resolve skill root directory"
                    );
                    diagnostics.push(SkillError::ReadDir {
                        path: root.clone(),
                        source,
                    });
                    continue;
                }
            };
            if !seen_roots.insert(canonical) {
                continue;
            }

            let skill_files = collect_skill_files_in_root(root, &mut diagnostics);
            for path in skill_files {
                match parse_skill_file(&path) {
                    Ok(skill) => {
                        registry.register(skill);
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "failed to load skill"
                        );
                        diagnostics.push(err);
                    }
                }
            }
        }

        SkillDiscovery {
            registry,
            diagnostics,
        }
    }

    /// Registers `skill` if its name is not already present, returning `true` when inserted.
    pub fn register(&mut self, skill: Skill) -> bool {
        if self.skills.contains_key(&skill.name) {
            return false;
        }
        self.skills.insert(skill.name.clone(), skill);
        true
    }

    /// Looks up a skill by name.
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    /// Returns all registered skills in deterministic name order.
    pub fn list(&self) -> Vec<&Skill> {
        self.skills.values().collect()
    }

    /// Returns all registered skills with [`SkillActivation::Always`] in deterministic name order.
    pub fn always_active(&self) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.activation == SkillActivation::Always)
            .collect()
    }

    /// Returns all registered skills with `user_invocable` enabled in deterministic name order.
    pub fn user_invocable(&self) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.user_invocable)
            .collect()
    }

    /// Returns all registered skills matching `tool_name` and optional `file_path` in name order.
    pub fn matching_skills(&self, tool_name: &str, file_path: Option<&str>) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.matches_tool_call(tool_name, file_path))
            .collect()
    }

    /// Returns the number of registered skills.
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Returns `true` when no skills are registered.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Renders `<skill name="...">...</skill>` blocks for all [`SkillActivation::Always`] skills
    /// in deterministic name order.
    ///
    /// Returns `None` when no always-active skills can be loaded.
    pub fn always_active_prompt(&self) -> Option<String> {
        let blocks: Vec<String> = self
            .always_active()
            .into_iter()
            .filter_map(|skill| match self.load_body(&skill.name) {
                Ok(body) => Some(format_skill_block(&skill.name, body.trim())),
                Err(err) => {
                    tracing::warn!(
                        skill = %skill.name,
                        error = %err,
                        "failed to load always-active skill body"
                    );
                    None
                }
            })
            .collect();
        (!blocks.is_empty()).then(|| blocks.join("\n\n"))
    }

    /// Renders a compact index of on-demand skills for system prompt injection without including
    /// skill bodies.
    ///
    /// Skills with [`SkillActivation::Always`] are excluded because their full bodies are injected
    /// at session start via [`SkillRegistry::always_active_prompt`]. Returns `None` when no
    /// on-demand skills are registered.
    pub fn prompt_index(&self) -> Option<String> {
        let mut on_demand = self
            .skills
            .values()
            .filter(|skill| skill.activation == SkillActivation::OnDemand)
            .peekable();
        on_demand.peek()?;

        let mut out = String::from(
            "Available skills (call `load_skill` with a skill name to read its full instructions):\n",
        );
        for skill in on_demand {
            out.push_str("- ");
            out.push_str(&skill.name);
            out.push_str(": ");
            out.push_str(&skill.description);
            out.push('\n');
        }
        Some(out)
    }

    /// Reads and returns the full Markdown body of `name` with its YAML frontmatter stripped.
    pub fn load_body(&self, name: &str) -> Result<String, SkillError> {
        let skill = self
            .get(name)
            .ok_or_else(|| SkillError::NotFound(name.to_owned()))?;
        let content =
            crate::read_regular_to_string(&skill.path).map_err(|source| SkillError::Io {
                path: skill.path.clone(),
                source,
            })?;
        let (_, body) = parse_skill_content(&skill.path, &content)?;
        Ok(body)
    }
}

/// Built-in tool that loads a skill's full Markdown instructions on demand.
#[derive(Debug, Clone)]
pub struct LoadSkillTool {
    registry: Arc<SkillRegistry>,
}

impl LoadSkillTool {
    /// Creates a new `load_skill` tool backed by `registry`.
    pub fn new(registry: Arc<SkillRegistry>) -> Self {
        Self { registry }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadSkillArgs {
    name: String,
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: LOAD_SKILL_TOOL_NAME.into(),
            description: "Load the full instructions for an available skill by name.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill to load."
                    }
                },
                "required": ["name"]
            }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("name".into()),
        }
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: LoadSkillArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let name = args.name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidArgs("name must not be empty".into()));
        }

        match self.registry.load_body(name) {
            Ok(body) => {
                let line_count = body.lines().count();
                let line_word = if line_count == 1 { "line" } else { "lines" };
                let (snippet, truncated, omitted_lines) =
                    truncate_display_text(&body, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
                let mut display = ToolDisplay::default()
                    .with_summary(name)
                    .with_preview(format!("{line_count} {line_word}"));
                if !snippet.is_empty() {
                    display = display.with_block(DisplayBlock::Markdown {
                        title: None,
                        content: snippet,
                        truncated,
                        omitted_lines: truncated.then_some(omitted_lines).flatten(),
                    });
                }
                let display = serde_json::to_value(display)
                    .expect("ToolDisplay serialization should never fail");
                Ok(ToolOutput::ok(body).with_display(display))
            }

            Err(SkillError::NotFound(missing)) => Err(ToolError::PreconditionFailed(format!(
                "unknown skill: {missing}"
            ))),

            Err(SkillError::Io { source, .. }) => Err(ToolError::Io(source)),

            Err(err) => Err(ToolError::PreconditionFailed(err.to_string())),
        }
    }
}

fn default_roots_from_env(
    cwd: &Path,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut roots = vec![
        cwd.join(".agents").join("skills"),
        cwd.join(".ox").join("skills"),
    ];

    if let Some(config_dir) = xdg::config_home_from(xdg_config_home, home) {
        roots.push(config_dir.join("ox").join("skills"));
    }

    if let Some(home_config_dir) = xdg::config_home_from(None, home) {
        let fallback = home_config_dir.join("ox").join("skills");
        if !roots.contains(&fallback) {
            roots.push(fallback);
        }
    }

    if let Some(home_dir) = home.filter(|value| !value.is_empty()).map(Path::new) {
        let agents_skills = home_dir.join(".agents").join("skills");
        if !roots.contains(&agents_skills) {
            roots.push(agents_skills);
        }
    }

    roots
}

fn collect_skill_files_in_root(root: &Path, diagnostics: &mut Vec<SkillError>) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(source) => {
            tracing::warn!(
                path = %root.display(),
                error = %source,
                "failed to read skill root directory"
            );
            diagnostics.push(SkillError::ReadDir {
                path: root.to_path_buf(),
                source,
            });
            return Vec::new();
        }
    };

    let mut skill_files = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(source) => {
                tracing::warn!(
                    path = %root.display(),
                    error = %source,
                    "failed to read entry in skill root directory"
                );
                diagnostics.push(SkillError::ReadDir {
                    path: root.to_path_buf(),
                    source,
                });
                continue;
            }
        };
        let entry_path = entry.path();
        if std::fs::symlink_metadata(&entry_path).is_ok_and(|meta| meta.file_type().is_symlink())
            && let Err(source) = std::fs::metadata(&entry_path)
        {
            tracing::warn!(
                path = %entry_path.display(),
                error = %source,
                "skipping dangling symlink in skill root"
            );
            diagnostics.push(SkillError::Io {
                path: entry_path,
                source,
            });
            continue;
        }

        let skill_file = entry_path.join(SKILL_FILENAME);
        match std::fs::symlink_metadata(&skill_file) {
            Ok(meta) => {
                if !meta.is_dir() {
                    skill_files.push(skill_file);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(source) => {
                tracing::warn!(
                    path = %skill_file.display(),
                    error = %source,
                    "failed to inspect skill file"
                );
                diagnostics.push(SkillError::Io {
                    path: skill_file,
                    source,
                });
            }
        }
    }
    skill_files.sort();
    skill_files
}

const KNOWN_FRONTMATTER_KEYS: &[&str] = &[
    "name",
    "description",
    "activation",
    "user-invocable",
    "on-files",
    "on-tools",
    "on-match",
];

const LIST_FRONTMATTER_KEYS: &[&str] = &["on-files", "on-tools"];

fn parse_skill_file(path: &Path) -> Result<Skill, SkillError> {
    let content = crate::read_regular_to_string(path).map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let (skill, _) = parse_skill_content(path, &content)?;
    Ok(skill)
}

fn parse_skill_content(path: &Path, content: &str) -> Result<(Skill, String), SkillError> {
    let (parsed, unknown_keys) = frontmatter::parse_for_keys(content, KNOWN_FRONTMATTER_KEYS)
        .map_err(|err| match err {
            FrontmatterError::Missing => SkillError::MissingFrontmatter {
                path: path.to_path_buf(),
            },

            FrontmatterError::Malformed(reason) => SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason,
            },
        })?;

    for key in &unknown_keys {
        tracing::debug!(
            path = %path.display(),
            key = %key,
            "ignoring unknown skill frontmatter key"
        );
    }

    if let Some(key) = parsed.first_unexpected_list_key(LIST_FRONTMATTER_KEYS) {
        return Err(SkillError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason: format!("frontmatter key `{key}` must be a scalar value"),
        });
    }

    let name = parsed
        .get("name")
        .ok_or_else(|| SkillError::MissingField {
            path: path.to_path_buf(),
            field: "name",
        })?
        .to_owned();
    let description = parsed
        .get("description")
        .ok_or_else(|| SkillError::MissingField {
            path: path.to_path_buf(),
            field: "description",
        })?
        .to_owned();

    let activation = match parsed.fields.get("activation").map(String::as_str) {
        None | Some("on-demand") => SkillActivation::OnDemand,
        Some("always") => SkillActivation::Always,
        Some(other) => {
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid activation `{other}`: expected `on-demand` or `always`"),
            });
        }
    };

    let user_invocable = match parsed.fields.get("user-invocable").map(String::as_str) {
        None => activation == SkillActivation::OnDemand,
        Some("true") => true,
        Some("false") => false,
        Some(other) => {
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid user-invocable `{other}`: expected `true` or `false`"),
            });
        }
    };

    let on_files = parsed.get_string_list("on-files").unwrap_or_default();
    let on_tools = parsed.get_string_list("on-tools").unwrap_or_default();
    let on_match = match parsed.fields.get("on-match").map(String::as_str) {
        None | Some("all") => SkillMatchMode::All,
        Some("any") => SkillMatchMode::Any,
        Some(other) => {
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid on-match `{other}`: expected `all` or `any`"),
            });
        }
    };

    let body = parsed.body.replace("\r\n", "\n");
    let skill = Skill {
        name,
        description,
        path: path.to_path_buf(),
        activation,
        user_invocable,
        on_files,
        on_tools,
        on_match,
    };
    Ok((skill, body))
}

#[cfg(test)]
mod tests;
