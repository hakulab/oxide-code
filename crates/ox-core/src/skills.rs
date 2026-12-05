//! Skill discovery (`SKILL.md`), frontmatter parsing, and on-demand loading.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use indoc::formatdoc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::frontmatter::{self, FrontmatterError};
use crate::hooks::glob_matches;
use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};
use crate::xdg;

/// Filename searched inside each skill directory.
pub const SKILL_FILENAME: &str = "SKILL.md";

/// Formats a `<skill name="...">` XML block wrapping `body`.
#[must_use]
pub fn format_skill_block(name: &str, body: &str) -> String {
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
    /// File path glob patterns that trigger automatic loading before matching tool calls.
    pub on_files: Vec<String>,
    /// Tool name glob patterns that trigger automatic loading before matching tool calls.
    pub on_tools: Vec<String>,
    /// Optional model or profile hint for agent roles.
    pub model: Option<String>,
    /// Optional tool allowlist for agent roles.
    pub tools: Option<Vec<String>>,
    /// Whether the skill can be invoked directly by the user as a `/<name>` slash command.
    pub user_invocable: bool,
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

    /// Returns `true` when this skill matches `tool_name` or optional `file_path`.
    pub fn matches_tool_call(&self, tool_name: &str, file_path: Option<&str>) -> bool {
        self.matches_tool(tool_name) || file_path.is_some_and(|path| self.matches_file(path))
    }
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
        let mut registry = Self::new();
        for root in roots {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };

            let mut skill_files: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join(SKILL_FILENAME))
                .filter(|path| path.is_file())
                .collect();
            skill_files.sort();

            for path in skill_files {
                if let Ok(skill) = parse_skill_file(&path) {
                    registry.register(skill);
                }
            }
        }
        registry
    }

    /// Discovers skills from [`Self::default_roots`] followed by `extra_roots`.
    pub fn discover_with_defaults(cwd: &Path, extra_roots: &[PathBuf]) -> Self {
        let mut roots = Self::default_roots(cwd);
        roots.extend(extra_roots.iter().cloned());
        Self::discover(&roots)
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

    /// Returns all registered skills matching `tool_name` or optional `file_path` in name order.
    pub fn matching_skills(&self, tool_name: &str, file_path: Option<&str>) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.matches_tool_call(tool_name, file_path))
            .collect()
    }

    /// Returns all registered skills with `user_invocable` enabled in deterministic name order.
    pub fn user_invocable(&self) -> Vec<&Skill> {
        self.skills
            .values()
            .filter(|skill| skill.user_invocable)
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

    /// Renders a compact skill index for system prompt injection without including skill bodies.
    ///
    /// Returns `None` when the registry is empty.
    pub fn prompt_index(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }

        let mut out = String::from(
            "Available skills (call `load_skill` with a skill name to read its full instructions):\n",
        );
        for skill in self.skills.values() {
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
        let content = std::fs::read_to_string(&skill.path).map_err(|source| SkillError::Io {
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
            name: "load_skill".into(),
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
            Ok(body) => Ok(ToolOutput::ok(body)),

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

    roots
}

fn parse_skill_file(path: &Path) -> Result<Skill, SkillError> {
    let content = std::fs::read_to_string(path).map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let (skill, _) = parse_skill_content(path, &content)?;
    Ok(skill)
}

fn parse_skill_content(path: &Path, content: &str) -> Result<(Skill, String), SkillError> {
    let parsed = frontmatter::parse(content).map_err(|err| match err {
        FrontmatterError::Missing => SkillError::MissingFrontmatter {
            path: path.to_path_buf(),
        },

        FrontmatterError::Malformed(reason) => SkillError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason,
        },
    })?;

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

    let activation = match parsed.get("activation") {
        None | Some("on_demand") => SkillActivation::OnDemand,
        Some("always") => SkillActivation::Always,
        Some(other) => {
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid activation `{other}`: expected `on_demand` or `always`"),
            });
        }
    };

    let on_files = parsed
        .get("on_files")
        .map(parse_csv_list)
        .unwrap_or_default();

    let on_tools = parsed
        .get("on_tools")
        .map(parse_csv_list)
        .unwrap_or_default();

    let model = parsed
        .get("model")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    let tools = parsed
        .get("tools")
        .map(parse_csv_list)
        .filter(|list| !list.is_empty());

    let user_invocable = match parsed.get("user_invocable") {
        None => activation == SkillActivation::OnDemand,
        Some("true") => true,
        Some("false") => false,
        Some(other) => {
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid user_invocable `{other}`: expected `true` or `false`"),
            });
        }
    };

    let body = parsed.body.replace("\r\n", "\n");
    let skill = Skill {
        name,
        description,
        path: path.to_path_buf(),
        activation,
        on_files,
        on_tools,
        model,
        tools,
        user_invocable,
    };
    Ok((skill, body))
}

fn parse_csv_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use super::*;

    fn write_skill(root: &Path, dir_name: &str, contents: &str) -> PathBuf {
        let skill_dir = root.join(dir_name);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        let path = skill_dir.join(SKILL_FILENAME);
        std::fs::write(&path, contents).expect("write SKILL.md");
        path
    }

    #[test]
    fn format_skill_prompt_omits_trailing_section_when_args_empty() {
        let prompt = format_skill_prompt("review", "\nCheck edge cases.\n", "");
        assert_eq!(
            prompt,
            indoc! {r#"
                <skill name="review">
                Check edge cases.
                </skill>
            "#}
            .trim_end()
        );
    }

    #[test]
    fn format_skill_prompt_appends_non_empty_args() {
        let prompt = format_skill_prompt("review", "\nCheck edge cases.\n", "focus on auth");
        assert_eq!(
            prompt,
            indoc! {r#"
                <skill name="review">
                Check edge cases.
                </skill>

                focus on auth
            "#}
            .trim_end()
        );
    }

    #[test]
    fn default_roots_orders_project_before_global_and_deduplicates_home() {
        let cwd = Path::new("/repo");
        let roots = default_roots_from_env(
            cwd,
            Some(OsStr::new("/xdg")),
            Some(OsStr::new("/home/user")),
        );
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/repo/.agents/skills"),
                PathBuf::from("/repo/.ox/skills"),
                PathBuf::from("/xdg/ox/skills"),
                PathBuf::from("/home/user/.config/ox/skills"),
            ]
        );

        let deduped = default_roots_from_env(
            cwd,
            Some(OsStr::new("/home/user/.config")),
            Some(OsStr::new("/home/user")),
        );
        assert_eq!(
            deduped,
            vec![
                PathBuf::from("/repo/.agents/skills"),
                PathBuf::from("/repo/.ox/skills"),
                PathBuf::from("/home/user/.config/ox/skills"),
            ]
        );
    }

    #[test]
    fn discover_orders_roots_with_project_precedence_and_skips_malformed() {
        let temp = TempDir::new().expect("tempdir");
        let local_root = temp.path().join("local");
        let global_root = temp.path().join("global");
        let missing_root = temp.path().join("missing");

        write_skill(
            &local_root,
            "deploy",
            indoc! {"
                ---
                name: deploy
                description: Local deploy override
                ---

                Local body.
            "},
        );
        write_skill(
            &local_root,
            "broken",
            indoc! {"
                # No frontmatter here
            "},
        );
        write_skill(
            &global_root,
            "deploy",
            indoc! {"
                ---
                name: deploy
                description: Global deploy
                ---

                Global body.
            "},
        );
        write_skill(
            &global_root,
            "review",
            indoc! {"
                ---
                name: 'review'
                description: \"Review code carefully\"
                ---

                Review body.
            "},
        );

        let registry = SkillRegistry::discover(&[missing_root, local_root, global_root]);
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());

        let names: Vec<&str> = registry.list().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["deploy", "review"]);
        assert_eq!(
            registry.get("deploy").expect("deploy").description,
            "Local deploy override"
        );
        assert_eq!(
            registry.get("review").expect("review").description,
            "Review code carefully"
        );
    }

    #[test]
    fn discover_with_defaults_includes_project_and_extra_roots() {
        let temp = TempDir::new().expect("tempdir");
        let cwd = temp.path().join("repo");
        let extra = temp.path().join("extra");

        write_skill(
            &cwd.join(".agents").join("skills"),
            "alpha",
            indoc! {"
                ---
                name: alpha
                description: Project skill
                ---

                Alpha body.
            "},
        );
        write_skill(
            &extra,
            "beta",
            indoc! {"
                ---
                name: beta
                description: Extra skill
                ---

                Beta body.
            "},
        );

        let registry = SkillRegistry::discover_with_defaults(&cwd, &[extra]);
        assert!(registry.get("alpha").is_some());
        assert!(registry.get("beta").is_some());
    }

    #[test]
    fn registry_filters_always_active_and_matching_skills_deterministically() {
        let temp = TempDir::new().expect("tempdir");
        write_skill(
            temp.path(),
            "always-b",
            indoc! {"
                ---
                name: always-b
                description: Always active B
                activation: always
                ---

                Always B body.
            "},
        );
        write_skill(
            temp.path(),
            "always-a",
            indoc! {"
                ---
                name: always-a
                description: Always active A
                activation: always
                ---

                Always A body.
            "},
        );
        write_skill(
            temp.path(),
            "rust-files",
            indoc! {"
                ---
                name: rust-files
                description: Triggered on Rust files
                on_files: *.rs, Cargo.toml
                ---

                Rust body.
            "},
        );
        write_skill(
            temp.path(),
            "edit-guard",
            indoc! {"
                ---
                name: edit-guard
                description: Triggered on edit tools
                on_tools: edit, write
                ---

                Edit body.
            "},
        );

        let registry = SkillRegistry::discover(&[temp.path().to_path_buf()]);
        let always: Vec<&str> = registry
            .always_active()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(always, vec!["always-a", "always-b"]);

        let matched: Vec<&str> = registry
            .matching_skills("edit", Some("crates/ox-core/src/lib.rs"))
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(matched, vec!["edit-guard", "rust-files"]);

        let invocable: Vec<&str> = registry
            .user_invocable()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(invocable, vec!["edit-guard", "rust-files"]);
    }

    #[test]
    fn prompt_index_returns_none_when_empty_and_formats_entries_deterministically() {
        let empty = SkillRegistry::new();
        assert!(empty.is_empty());
        assert_eq!(empty.prompt_index(), None);

        let mut registry = SkillRegistry::new();
        assert!(registry.register(Skill {
            name: "zeta".into(),
            description: "Last alphabetically".into(),
            path: PathBuf::from("/z/SKILL.md"),
            activation: SkillActivation::OnDemand,
            on_files: Vec::new(),
            on_tools: Vec::new(),
            model: None,
            tools: None,
            user_invocable: true,
        }));
        assert!(registry.register(Skill {
            name: "alpha".into(),
            description: "First alphabetically".into(),
            path: PathBuf::from("/a/SKILL.md"),
            activation: SkillActivation::OnDemand,
            on_files: Vec::new(),
            on_tools: Vec::new(),
            model: None,
            tools: None,
            user_invocable: true,
        }));
        assert!(!registry.register(Skill {
            name: "alpha".into(),
            description: "Duplicate ignored".into(),
            path: PathBuf::from("/dup/SKILL.md"),
            activation: SkillActivation::OnDemand,
            on_files: Vec::new(),
            on_tools: Vec::new(),
            model: None,
            tools: None,
            user_invocable: true,
        }));

        let index = registry.prompt_index().expect("non-empty index");
        assert_eq!(
            index,
            indoc! {"
                Available skills (call `load_skill` with a skill name to read its full instructions):
                - alpha: First alphabetically
                - zeta: Last alphabetically
            "}
        );
    }

    #[test]
    fn load_body_strips_frontmatter_and_reports_unknown_skill() {
        let temp = TempDir::new().expect("tempdir");
        write_skill(
            temp.path(),
            "rust",
            indoc! {"
                ---
                # Comment inside frontmatter
                name: rust
                description: Rust guidelines
                extra: ignored
                ---

                # Rust

                Follow clippy.
            "},
        );

        let registry = SkillRegistry::discover(&[temp.path().to_path_buf()]);
        let body = registry.load_body("rust").expect("load rust body");
        assert_eq!(
            body,
            indoc! {"
                # Rust

                Follow clippy.
            "}
        );

        let err = registry.load_body("missing").expect_err("unknown skill");
        assert!(matches!(err, SkillError::NotFound(name) if name == "missing"));
    }

    #[tokio::test]
    async fn load_skill_tool_returns_body_and_handles_errors() {
        let temp = TempDir::new().expect("tempdir");
        write_skill(
            temp.path(),
            "testing",
            indoc! {"
                ---
                name: testing
                description: Test authoring rules
                ---

                Run cargo test.
            "},
        );

        let registry = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
        let tool = LoadSkillTool::new(registry);
        assert_eq!(tool.spec().name, "load_skill");

        let ctx = ToolContext::new(temp.path());
        let output = tool
            .execute(&ctx, json!({ "name": "testing" }))
            .await
            .expect("load skill");
        assert!(!output.is_error);
        assert_eq!(output.content, "Run cargo test.\n");

        let unknown = tool
            .execute(&ctx, json!({ "name": "nope" }))
            .await
            .expect_err("unknown skill error");
        assert!(matches!(unknown, ToolError::PreconditionFailed(msg) if msg.contains("nope")));

        let empty = tool
            .execute(&ctx, json!({ "name": "   " }))
            .await
            .expect_err("empty name error");
        assert!(matches!(empty, ToolError::InvalidArgs(_)));

        let invalid = tool
            .execute(&ctx, json!({}))
            .await
            .expect_err("missing field error");
        assert!(matches!(invalid, ToolError::InvalidArgs(_)));
    }

    #[test]
    fn parse_skill_content_validates_required_fields_and_maps_errors() {
        let path = Path::new("/skills/demo/SKILL.md");

        assert!(matches!(
            parse_skill_content(path, "no frontmatter"),
            Err(SkillError::MissingFrontmatter { .. })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: demo
                "}
            ),
            Err(SkillError::MalformedFrontmatter { .. })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    description: only desc
                    ---
                "}
            ),
            Err(SkillError::MissingField { field: "name", .. })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: only-name
                    ---
                "}
            ),
            Err(SkillError::MissingField {
                field: "description",
                ..
            })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: bad-activation
                    description: Invalid activation mode
                    activation: never
                    ---
                "}
            ),
            Err(SkillError::MalformedFrontmatter { reason, .. }) if reason.contains("invalid activation")
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: bad-invocable
                    description: Invalid user_invocable flag
                    user_invocable: maybe
                    ---
                "}
            ),
            Err(SkillError::MalformedFrontmatter { reason, .. }) if reason.contains("invalid user_invocable")
        ));
    }

    #[test]
    fn parse_skill_content_parses_activation_matchers_and_role_metadata() {
        let path = Path::new("/skills/rust/SKILL.md");
        let (skill, _) = parse_skill_content(
            path,
            indoc! {"
                ---
                name: rust-role
                description: Rust coding rules and reviewer role
                activation: always
                on_files: *.rs, Cargo.toml, docs/*
                on_tools: edit, write, mcp__*
                model: claude-sonnet-5-5
                tools: read, grep, glob
                ---

                Always run clippy.
            "},
        )
        .expect("parse extended frontmatter");

        assert_eq!(skill.activation, SkillActivation::Always);
        assert!(!skill.user_invocable);
        assert_eq!(skill.on_files, vec!["*.rs", "Cargo.toml", "docs/*"]);
        assert_eq!(skill.on_tools, vec!["edit", "write", "mcp__*"]);
        assert_eq!(skill.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(
            skill.tools,
            Some(vec!["read".into(), "grep".into(), "glob".into()])
        );

        let (explicit_true, _) = parse_skill_content(
            path,
            indoc! {"
                ---
                name: always-invocable
                description: Always active yet user-invocable
                activation: always
                user_invocable: true
                ---

                Body.
            "},
        )
        .expect("parse explicit user_invocable true");
        assert!(explicit_true.user_invocable);

        let (explicit_false, _) = parse_skill_content(
            path,
            indoc! {"
                ---
                name: hidden-skill
                description: On-demand but not user-invocable
                user_invocable: false
                ---

                Body.
            "},
        )
        .expect("parse explicit user_invocable false");
        assert!(!explicit_false.user_invocable);

        assert!(skill.matches_file("src/main.rs"));
        assert!(skill.matches_file("crates/ox-core/Cargo.toml"));
        assert!(skill.matches_file("docs/reference/skills.md"));
        assert!(!skill.matches_file("README.md"));

        assert!(skill.matches_tool("edit"));
        assert!(skill.matches_tool("mcp__git_diff"));
        assert!(!skill.matches_tool("bash"));

        assert!(skill.matches_tool_call("bash", Some("src/lib.rs")));
        assert!(skill.matches_tool_call("write", None));
        assert!(!skill.matches_tool_call("bash", Some("README.md")));
    }

    #[tokio::test]
    async fn load_skill_tool_rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(SkillRegistry::new());
        let tool = LoadSkillTool::new(registry);
        let ctx = ToolContext::new(dir.path());

        let err = tool
            .execute(&ctx, json!({ "name": "rust", "extra": true }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }
}
