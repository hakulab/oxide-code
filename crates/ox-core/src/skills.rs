//! Skill discovery (`SKILL.md`), frontmatter parsing, and on-demand loading.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Filename searched inside each skill directory.
pub const SKILL_FILENAME: &str = "SKILL.md";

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

/// Metadata for a discovered `SKILL.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Unique skill identifier from frontmatter.
    pub name: String,
    /// Short description shown in the prompt index.
    pub description: String,
    /// Absolute or resolved path to the `SKILL.md` file.
    pub path: PathBuf,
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
    /// Project-local roots precede global roots so local skills override global ones on name
    /// collision:
    /// 1. `<cwd>/.agents/skills`
    /// 2. `<cwd>/.ox/skills`
    /// 3. `$XDG_CONFIG_HOME/ox/skills`
    /// 4. `~/.config/ox/skills`
    pub fn default_roots(cwd: &Path) -> Vec<PathBuf> {
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let home = std::env::var("HOME").ok();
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
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots = vec![
        cwd.join(".agents").join("skills"),
        cwd.join(".ox").join("skills"),
    ];

    if let Some(xdg) = xdg_config_home.filter(|value| !value.trim().is_empty()) {
        roots.push(PathBuf::from(xdg).join("ox").join("skills"));
    }

    if let Some(home_dir) = home.filter(|value| !value.trim().is_empty()) {
        let fallback = PathBuf::from(home_dir)
            .join(".config")
            .join("ox")
            .join("skills");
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
    let normalized = content.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Err(SkillError::MissingFrontmatter {
            path: path.to_path_buf(),
        });
    };

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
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
            return Err(SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("expected `key: value`, got `{trimmed}`"),
            });
        };

        let key = key.trim();
        let value = parse_yaml_scalar(raw_value.trim()).map_err(|reason| {
            SkillError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason,
            }
        })?;

        match key {
            "name" => name = Some(value),
            "description" => description = Some(value),
            _ => {}
        }
    }

    let Some(offset) = body_offset else {
        return Err(SkillError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason: "unclosed frontmatter block".into(),
        });
    };

    let name = name
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SkillError::MissingField {
            path: path.to_path_buf(),
            field: "name",
        })?;
    let description = description
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SkillError::MissingField {
            path: path.to_path_buf(),
            field: "description",
        })?;

    let body = rest[offset..].trim_start_matches('\n').to_owned();
    let skill = Skill {
        name,
        description,
        path: path.to_path_buf(),
    };
    Ok((skill, body))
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
    fn default_roots_orders_project_before_global_and_deduplicates_home() {
        let cwd = Path::new("/repo");
        let roots = default_roots_from_env(cwd, Some("/xdg"), Some("/home/user"));
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/repo/.agents/skills"),
                PathBuf::from("/repo/.ox/skills"),
                PathBuf::from("/xdg/ox/skills"),
                PathBuf::from("/home/user/.config/ox/skills"),
            ]
        );

        let deduped = default_roots_from_env(cwd, Some("/home/user/.config"), Some("/home/user"));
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
    fn prompt_index_returns_none_when_empty_and_formats_entries_deterministically() {
        let empty = SkillRegistry::new();
        assert!(empty.is_empty());
        assert_eq!(empty.prompt_index(), None);

        let mut registry = SkillRegistry::new();
        assert!(registry.register(Skill {
            name: "zeta".into(),
            description: "Last alphabetically".into(),
            path: PathBuf::from("/z/SKILL.md"),
        }));
        assert!(registry.register(Skill {
            name: "alpha".into(),
            description: "First alphabetically".into(),
            path: PathBuf::from("/a/SKILL.md"),
        }));
        assert!(!registry.register(Skill {
            name: "alpha".into(),
            description: "Duplicate ignored".into(),
            path: PathBuf::from("/dup/SKILL.md"),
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
    fn parse_skill_content_handles_quotes_crlf_and_error_cases() {
        let path = Path::new("/skills/demo/SKILL.md");

        let crlf = indoc! {"
            ---
            name: \"demo\"
            description: 'It''s a \"demo\"'
            ---

            Body
        "}
        .replace('\n', "\r\n");
        let (skill, body) = parse_skill_content(path, &crlf).expect("parse crlf");
        assert_eq!(skill.name, "demo");
        assert_eq!(skill.description, "It's a \"demo\"");
        assert_eq!(body, "Body\n");

        let escaped = indoc! {r#"
            ---
            name: "a\\b"
            description: "line1\n\t\"ok\""
            ---
            Body
        "#};
        let (skill, _) = parse_skill_content(path, escaped).expect("parse escapes");
        assert_eq!(skill.name, "a\\b");
        assert_eq!(skill.description, "line1\n\t\"ok\"");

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
                    not-a-pair
                    ---
                "}
            ),
            Err(SkillError::MalformedFrontmatter { .. })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: \"unclosed
                    description: ok
                    ---
                "}
            ),
            Err(SkillError::MalformedFrontmatter { .. })
        ));
        assert!(matches!(
            parse_skill_content(
                path,
                indoc! {"
                    ---
                    name: 'unclosed
                    description: ok
                    ---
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
    }
}
