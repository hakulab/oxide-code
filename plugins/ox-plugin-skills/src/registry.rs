//! Skill discovery (`SKILL.md`), frontmatter parsing, and root precedence.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use globset::Glob;
use indoc::formatdoc;
use ox_frontmatter::{self as frontmatter, FrontmatterError};
use ox_protocol::prompt::escape_xml_attr;
use ox_sys::xdg;

/// Filename searched inside each skill directory.
pub const SKILL_FILENAME: &str = "SKILL.md";

/// Tool name advertised by `ox-plugin-skills` for on-demand loading.
pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";

/// Canonical context-tag prefix emitted for loaded skills.
pub const SKILL_TAG_PREFIX: &str = "skill:";

/// Returns the canonical context tag (`"skill:<name>"`) for `name`.
#[must_use]
pub fn skill_tag(name: &str) -> String {
    format!("{SKILL_TAG_PREFIX}{name}")
}

/// Returns `true` when `tag` identifies `skill_name`, matching both canonical `"skill:<name>"`
/// tags and legacy bare `"<name>"` tags from persisted SQLite sessions.
#[must_use]
pub fn tag_matches_skill(tag: &str, skill_name: &str) -> bool {
    tag.strip_prefix(SKILL_TAG_PREFIX).unwrap_or(tag) == skill_name
}

/// Formats a `<skill name="...">` XML block wrapping `body`.
#[must_use]
pub fn format_skill_block(name: &str, body: &str) -> String {
    let name = escape_xml_attr(name);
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
        source: io::Error,
    },

    /// Underlying filesystem I/O error.
    #[error("failed to read skill file {path}: {source}")]
    Io {
        /// Path to the unreadable skill file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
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
    /// Whether the skill can be invoked directly by the user as a slash or inline command.
    pub user_invocable: bool,
    /// File path glob patterns that trigger automatic loading after successful matching tool calls.
    pub on_files: Vec<String>,
    /// Tool name glob patterns that trigger automatic loading after successful matching tool calls.
    pub on_tools: Vec<String>,
    /// Combinator applied when both `on_files` and `on_tools` are non-empty.
    pub on_match: SkillMatchMode,
}

impl Skill {
    /// Returns `true` when this skill declares at least one `on_tools` or `on_files` matcher.
    #[must_use]
    pub fn has_tool_matchers(&self) -> bool {
        !self.on_tools.is_empty() || !self.on_files.is_empty()
    }

    /// Returns `true` when any `on_tools` glob matches `tool_name`.
    #[must_use]
    pub fn matches_tool(&self, tool_name: &str) -> bool {
        self.on_tools
            .iter()
            .any(|pattern| glob_matches(pattern, tool_name))
    }

    /// Returns `true` when any `on_files` glob matches `file_path` or its file name.
    #[must_use]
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
    #[must_use]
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
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Discovers `*/SKILL.md` files across `roots` in precedence order.
    ///
    /// Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without
    /// aborting discovery. Earlier roots win on name collision.
    #[must_use]
    pub fn discover(roots: &[PathBuf]) -> Self {
        Self::discover_with_diagnostics(roots).registry
    }

    /// Discovers `*/SKILL.md` files across `roots` in precedence order, returning both the loaded
    /// [`SkillRegistry`] and any per-root or per-entry `SkillError` diagnostics.
    #[must_use]
    pub fn discover_with_diagnostics(roots: &[PathBuf]) -> SkillDiscovery {
        let mut registry = Self::new();
        let mut diagnostics = Vec::new();
        let mut seen_roots = BTreeSet::new();

        for root in roots {
            let canonical = match canonicalize_if_present(root) {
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
                        _ = registry.register(skill);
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
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    /// Returns all registered skills in deterministic name order.
    #[must_use]
    pub fn list(&self) -> Vec<&Skill> {
        self.skills.values().collect()
    }

    /// Returns all registered skills with [`SkillActivation::Always`] in deterministic name order.
    #[must_use]
    pub fn always_active(&self) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.activation == SkillActivation::Always)
            .collect()
    }

    /// Returns all registered skills with `user_invocable` enabled in deterministic name order.
    #[must_use]
    pub fn user_invocable(&self) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.user_invocable)
            .collect()
    }

    /// Returns `true` when any discovered skill declares `on-tools` or `on-files` matchers.
    #[must_use]
    pub fn has_tool_matchers(&self) -> bool {
        self.skills.values().any(Skill::has_tool_matchers)
    }

    /// Returns all registered skills matching `tool_name` and optional `file_path` in name order.
    #[must_use]
    pub fn matching_skills(&self, tool_name: &str, file_path: Option<&str>) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.matches_tool_call(tool_name, file_path))
            .collect()
    }

    /// Returns the number of registered skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Returns `true` when no skills are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Renders a compact index of on-demand skills for system prompt injection without including
    /// skill bodies.
    #[must_use]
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
        let content = read_regular_to_string(&skill.path).map_err(|source| SkillError::Io {
            path: skill.path.clone(),
            source,
        })?;
        let (_, body) = parse_skill_content(&skill.path, &content)?;
        Ok(body)
    }
}

/// Computes the ordered skill search roots for `workdir`, honoring trust gating and precedence:
///
/// 1. `<workdir>/.agents/skills` and `<workdir>/.ox/skills` (only when `trusted` is `true`)
/// 2. `user_skills_dir` (when provided)
/// 3. Global roots (`$XDG_CONFIG_HOME/ox/skills`, `~/.config/ox/skills`, `~/.agents/skills`) when
///    `include_global_roots` is `true`
/// 4. `package_skill_dirs` in reverse order (so later packages win on name collision)
#[must_use]
pub fn collect_skill_roots(
    workdir: &Path,
    trusted: bool,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
    include_global_roots: bool,
) -> Vec<PathBuf> {
    let xdg_env = std::env::var_os("XDG_CONFIG_HOME");
    let home_env = std::env::var_os("HOME");
    collect_skill_roots_from_env(
        workdir,
        trusted,
        user_skills_dir,
        package_skill_dirs,
        include_global_roots,
        xdg_env.as_deref(),
        home_env.as_deref(),
    )
}

fn collect_skill_roots_from_env(
    workdir: &Path,
    trusted: bool,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
    include_global_roots: bool,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if trusted {
        roots.push(workdir.join(".agents").join("skills"));
        roots.push(workdir.join(".ox").join("skills"));
    }
    if let Some(dir) = user_skills_dir {
        roots.push(dir.to_path_buf());
    }
    if include_global_roots {
        if let Some(config_dir) = xdg::config_home_from(xdg_config_home, home) {
            let xdg_skills = config_dir.join("ox").join("skills");
            if !roots.contains(&xdg_skills) {
                roots.push(xdg_skills);
            }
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
    }
    roots.extend(package_skill_dirs.iter().rev().cloned());
    roots
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    Glob::new(pattern).is_ok_and(|glob| glob.compile_matcher().is_match(text))
}

fn read_regular_to_string(path: &Path) -> io::Result<String> {
    let Some(mut file) = ox_sys::fs::open_regular_nonblocking(path)? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    };
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

fn canonicalize_if_present(path: &Path) -> io::Result<Option<PathBuf>> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                Err(err)
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(err),
    }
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
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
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
    let content = read_regular_to_string(path).map_err(|source| SkillError::Io {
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
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use super::{SKILL_FILENAME, SkillRegistry, collect_skill_roots};

    fn write_raw_skill(root: &std::path::Path, dir: &str, content: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join(SKILL_FILENAME), content).expect("write SKILL.md");
    }

    #[test]
    fn root_precedence_symlink_dedup_fault_isolation_and_match_modes() {
        let dir = TempDir::new().expect("tempdir");
        let project = dir.path().join("project");
        let user = dir.path().join("user");
        let pkg = dir.path().join("pkg");

        write_raw_skill(
            &project.join(".ox").join("skills"),
            "shared",
            indoc! {"
                ---
                name: shared
                description: Project wins
                on-files: ['*.rs']
                on-tools: [edit]
                on-match: all
                ---
                Project body.
            "},
        );
        write_raw_skill(
            &user,
            "shared",
            indoc! {"
                ---
                name: shared
                description: User shadowed
                ---
                User body.
            "},
        );
        write_raw_skill(
            &user,
            "broken",
            indoc! {"
                ---
                name: broken
                description: Bad activation
                activation: invalid
                ---
                Broken.
            "},
        );
        write_raw_skill(
            &pkg,
            "any-match",
            indoc! {"
                ---
                name: any-match
                description: Matches tool or file
                on-files: ['*.toml']
                on-tools: [bash]
                on-match: any
                ---
                Any body.
            "},
        );

        let symlink_user = dir.path().join("user-link");
        std::os::unix::fs::symlink(&user, &symlink_user).expect("symlink user root");

        let trusted_roots = collect_skill_roots(
            &project,
            true,
            Some(&user),
            &[pkg.clone(), symlink_user],
            false,
        );
        let discovery = SkillRegistry::discover_with_diagnostics(&trusted_roots);
        assert_eq!(discovery.diagnostics.len(), 1);
        assert_eq!(
            discovery
                .registry
                .get("shared")
                .expect("shared skill")
                .description,
            "Project wins"
        );
        assert_eq!(discovery.registry.len(), 2);

        // `on-match: all` requires both tool and file, while `on-match: any` fires on either.
        let both: Vec<&str> = discovery
            .registry
            .matching_skills("edit", Some("src/lib.rs"))
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(both, vec!["shared"]);

        let tool_only: Vec<&str> = discovery
            .registry
            .matching_skills("bash", Some("src/lib.rs"))
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(tool_only, vec!["any-match"]);

        // Untrusted omits project roots so user version wins.
        let untrusted_roots = collect_skill_roots(&project, false, Some(&user), &[pkg], false);
        let untrusted = SkillRegistry::discover(&untrusted_roots);
        assert_eq!(
            untrusted.get("shared").expect("user shared").description,
            "User shadowed"
        );
    }
}
