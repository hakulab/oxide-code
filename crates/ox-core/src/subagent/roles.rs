//! Declarative named subagent role discovery (`agents/<name>.md`) and frontmatter parsing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use thiserror::Error;

use crate::client::ReasoningEffort;
use crate::frontmatter::{self, Frontmatter, FrontmatterError};

/// Named subagent role definition parsed from an `agents/<name>.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRole {
    /// Unique role identifier from frontmatter.
    pub name: String,
    /// Short description advertised in `invoke_subagent`.
    pub description: String,
    /// Optional profile name from `[profiles]` in configuration.
    pub profile: Option<String>,
    /// Optional model key or wire model identifier.
    pub model: Option<String>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional allowlist of tool names available to this role.
    pub tools: Option<Vec<String>>,
    /// Optional maximum turn cap for this role.
    pub max_turns: Option<usize>,
    /// Whether mutating tools (`write`, `edit`, `bash`) are stripped for this role.
    pub read_only: bool,
    /// Optional system prompt extracted from the trimmed Markdown body.
    pub system_prompt: Option<String>,
}

/// Errors produced while reading or parsing a subagent role definition.
#[derive(Debug, Error)]
pub enum SubagentRoleError {
    /// Underlying filesystem I/O error.
    #[error("failed to read subagent role file {path}: {source}")]
    Io {
        /// Path to the unreadable role file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Role file did not begin with a `---` YAML frontmatter block.
    #[error("missing YAML frontmatter in {path}")]
    MissingFrontmatter {
        /// Path to the role file.
        path: PathBuf,
    },

    /// Role frontmatter was unclosed, malformed, or contained an invalid field value.
    #[error("malformed YAML frontmatter in {path}: {reason}")]
    MalformedFrontmatter {
        /// Path to the role file.
        path: PathBuf,
        /// Description of the parse or validation failure.
        reason: String,
    },

    /// Required frontmatter field was missing or empty.
    #[error("missing required frontmatter field `{field}` in {path}")]
    MissingField {
        /// Path to the role file.
        path: PathBuf,
        /// Name of the missing field.
        field: &'static str,
    },

    /// Frontmatter specified both `model` and `profile`, which are mutually exclusive.
    #[error("subagent role in {path} cannot specify both `model` and `profile`")]
    ConflictingModelAndProfile {
        /// Path to the role file.
        path: PathBuf,
    },
}

/// Registry of discovered named subagent roles ordered deterministically by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubagentRoleRegistry {
    roles: BTreeMap<String, SubagentRole>,
}

impl SubagentRoleRegistry {
    /// Creates an empty subagent role registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Discovers non-hidden `*.md` role files across `roots` in precedence order.
    ///
    /// Missing roots, unreadable directories, and malformed files are logged and skipped without
    /// aborting discovery. Symlinks to regular files are followed, entries within each root are
    /// sorted deterministically by filename, and the first seen definition wins on name collision.
    #[must_use]
    pub fn discover(roots: &[PathBuf]) -> Self {
        let mut registry = Self::new();

        for root in roots {
            let entries = match std::fs::read_dir(root) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        root = %root.display(),
                        error = %err,
                        "failed to read subagent roles directory"
                    );
                    continue;
                }
            };

            let mut files = Vec::new();
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        tracing::warn!(
                            root = %root.display(),
                            error = %err,
                            "failed to read subagent role directory entry"
                        );
                        continue;
                    }
                };
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let is_md = path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
                if file_name.starts_with('.') || !is_md {
                    continue;
                }
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.is_file() => files.push(path),
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "skipping unreadable subagent role file"
                        );
                    }
                }
            }

            files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

            for path in files {
                match parse_role_file(&path) {
                    Ok(role) => {
                        _ = registry.register(role);
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "skipping invalid subagent role file"
                        );
                    }
                }
            }
        }

        registry
    }

    /// Registers `role` if its name is not already present, returning `true` when inserted.
    pub fn register(&mut self, role: SubagentRole) -> bool {
        if self.roles.contains_key(&role.name) {
            return false;
        }
        self.roles.insert(role.name.clone(), role);
        true
    }

    /// Looks up a role by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SubagentRole> {
        self.roles.get(name)
    }

    /// Returns all registered roles in deterministic name order.
    #[must_use]
    pub fn list(&self) -> Vec<&SubagentRole> {
        self.roles.values().collect()
    }

    /// Returns the number of registered roles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.roles.len()
    }

    /// Returns `true` when no roles are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roles.is_empty()
    }
}

/// Reads and parses a [`SubagentRole`] from `path`.
pub fn parse_role_file(path: &Path) -> Result<SubagentRole, SubagentRoleError> {
    let content = std::fs::read_to_string(path).map_err(|source| SubagentRoleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_role_content(path, &content)
}

/// Parses a [`SubagentRole`] from YAML frontmatter and Markdown body `content`.
pub fn parse_role_content(path: &Path, content: &str) -> Result<SubagentRole, SubagentRoleError> {
    let parsed = frontmatter::parse(content).map_err(|err| match err {
        FrontmatterError::Missing => SubagentRoleError::MissingFrontmatter {
            path: path.to_path_buf(),
        },

        FrontmatterError::Malformed(reason) => SubagentRoleError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason,
        },
    })?;

    let name = required_trimmed(&parsed, path, "name")?;
    let description = required_trimmed(&parsed, path, "description")?;

    let profile = optional_trimmed(&parsed, "profile");
    let model = optional_trimmed(&parsed, "model");
    if profile.is_some() && model.is_some() {
        return Err(SubagentRoleError::ConflictingModelAndProfile {
            path: path.to_path_buf(),
        });
    }

    let reasoning_effort = match optional_trimmed(&parsed, "reasoning_effort") {
        Some(raw) => Some(ReasoningEffort::from_str(&raw).map_err(|reason| {
            SubagentRoleError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason,
            }
        })?),
        None => None,
    };

    let tools = parse_optional_tools(&parsed);

    let max_turns = match optional_trimmed(&parsed, "max_turns") {
        Some(raw) => {
            let parsed_turns =
                raw.parse::<usize>()
                    .map_err(|_| SubagentRoleError::MalformedFrontmatter {
                        path: path.to_path_buf(),
                        reason: format!("invalid max_turns `{raw}`: expected an integer >= 1"),
                    })?;
            if parsed_turns == 0 {
                return Err(SubagentRoleError::MalformedFrontmatter {
                    path: path.to_path_buf(),
                    reason: "invalid max_turns `0`: expected an integer >= 1".to_owned(),
                });
            }
            Some(parsed_turns)
        }
        None => None,
    };

    let read_only = match optional_trimmed(&parsed, "read_only").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => {
            return Err(SubagentRoleError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid read_only `{other}`: expected `true` or `false`"),
            });
        }
    };

    let body = parsed.body.replace("\r\n", "\n");
    let trimmed_body = body.trim();
    let system_prompt = (!trimmed_body.is_empty()).then(|| trimmed_body.to_owned());

    Ok(SubagentRole {
        name,
        description,
        profile,
        model,
        reasoning_effort,
        tools,
        max_turns,
        read_only,
        system_prompt,
    })
}

fn required_trimmed(
    parsed: &Frontmatter<'_>,
    path: &Path,
    field: &'static str,
) -> Result<String, SubagentRoleError> {
    optional_trimmed(parsed, field).ok_or_else(|| SubagentRoleError::MissingField {
        path: path.to_path_buf(),
        field,
    })
}

fn optional_trimmed(parsed: &Frontmatter<'_>, key: &str) -> Option<String> {
    parsed
        .get(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_optional_tools(parsed: &Frontmatter<'_>) -> Option<Vec<String>> {
    if let Some(items) = parsed.get_list("tools") {
        let list = items
            .iter()
            .map(|item| item.trim())
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect();
        return Some(list);
    }

    parsed.get("tools").map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    })
}
