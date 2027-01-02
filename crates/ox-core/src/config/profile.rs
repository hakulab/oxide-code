//! Unified named agent profile schema, Markdown / TOML parsing, and directory discovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use serde::de::{self, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use super::ConfigError;
use super::loader::{list_regular_files_with_extensions, read_toml_file};
use crate::client::ReasoningEffort;
use crate::frontmatter::{self, Frontmatter, FrontmatterError};

const KNOWN_FRONTMATTER_KEYS: &[&str] = &[
    "name",
    "description",
    "model",
    "model_roles",
    "reasoning_effort",
    "skills",
    "tools",
    "sections",
    "exclude_sections",
    "read_only",
    "max_turns",
];

const LIST_FRONTMATTER_KEYS: &[&str] = &["skills", "tools", "sections", "exclude_sections"];
const MAP_FRONTMATTER_KEYS: &[&str] = &["model_roles"];

/// Unified named agent profile usable from CLI (`--profile`), subagents (`invoke_subagent`),
/// TUI (`/profile`), and `host/complete`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct AgentProfile {
    /// Optional short description advertised in `invoke_subagent` and `/profile`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional model key in `[models]`, `@<role>` alias, or raw wire model identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Profile-local logical model role aliases (`role` -> model key or `@other_role`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_roles: BTreeMap<String, String>,
    /// Optional default reasoning effort level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional system prompt applied to the agent run (supports `{{cwd}}` and `{{model}}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Skill names pinned at session start from the skill registry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Optional allowlist of tool names exposed to the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Optional allowlist of inherited system prompt section names (such as `"instructions"`,
    /// `"skills"`, or plugin section names).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<String>>,
    /// Inherited system prompt section names excluded from the rendered prompt.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_sections: Vec<String>,
    /// Keeps only tools declaring [`ToolSpec::read_only`](crate::message::ToolSpec::read_only) as
    /// `true` when `true`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Optional maximum turn cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentProfileTable {
    description: Option<String>,
    model: Option<String>,
    #[serde(default)]
    model_roles: BTreeMap<String, String>,
    reasoning_effort: Option<ReasoningEffort>,
    system_prompt: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    tools: Option<Vec<String>>,
    sections: Option<Vec<String>>,
    #[serde(default)]
    exclude_sections: Vec<String>,
    #[serde(default)]
    read_only: bool,
    max_turns: Option<usize>,
}

impl<'de> Deserialize<'de> for AgentProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AgentProfileVisitor;

        impl<'de> Visitor<'de> for AgentProfileVisitor {
            type Value = AgentProfile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a model name string or an agent profile table")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(E::custom("profile model must not be empty"));
                }
                Ok(AgentProfile {
                    model: Some(trimmed.to_owned()),
                    ..AgentProfile::default()
                })
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let table = AgentProfileTable::deserialize(MapAccessDeserializer::new(map))?;
                if table.max_turns == Some(0) {
                    return Err(de::Error::custom("max_turns must be at least 1"));
                }

                let model_roles =
                    normalize_model_roles(table.model_roles).map_err(de::Error::custom)?;

                Ok(AgentProfile {
                    description: normalize_optional_string(table.description),
                    model: normalize_optional_string(table.model),
                    model_roles,
                    reasoning_effort: table.reasoning_effort,
                    system_prompt: normalize_optional_string(table.system_prompt),
                    skills: normalize_string_list(table.skills),
                    tools: table.tools.map(normalize_string_list),
                    sections: table.sections.map(normalize_string_list),
                    exclude_sections: normalize_string_list(table.exclude_sections),
                    read_only: table.read_only,
                    max_turns: table.max_turns,
                })
            }
        }

        deserializer.deserialize_any(AgentProfileVisitor)
    }
}

/// Errors produced while resolving a `@<role>` logical model role alias.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum ModelRoleError {
    /// Role reference was `@` without a role name.
    #[error("model role alias `@` must include a role name")]
    EmptyRole,

    /// Role name was not found in the active profile or base configuration `model_roles`.
    #[error("{}", format_unknown_model_role(role, available))]
    UnknownRole {
        /// Missing role name without the leading `@`.
        role: String,
        /// Sorted available role names across active profile and base configuration.
        available: Vec<String>,
    },

    /// Role alias resolution formed a cycle (for example `@a -> @b -> @a`).
    #[error("cyclic model role alias: {}", chain.join(" -> "))]
    Cycle {
        /// Ordered `@role` chain showing the cycle.
        chain: Vec<String>,
    },
}

fn format_unknown_model_role(role: &str, available: &[String]) -> String {
    if available.is_empty() {
        format!("unknown model role `@{role}` (no model_roles configured)")
    } else {
        let names = available
            .iter()
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("unknown model role `@{role}` (available roles: {names})")
    }
}

/// Looks up a named [`AgentProfile`] in `profiles` after trimming `raw_name`, returning a
/// formatted error listing available profiles when absent.
pub fn lookup_profile<'a>(
    profiles: &'a BTreeMap<String, AgentProfile>,
    raw_name: &'a str,
    source_label: &str,
) -> Result<(&'a str, &'a AgentProfile), String> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(format!("{source_label} must not be empty"));
    }
    if let Some(found) = profiles.get(name) {
        return Ok((name, found));
    }
    Err(format_missing_profile(
        &format!("{source_label} `{name}` not found"),
        profiles,
    ))
}

pub(crate) fn format_missing_profile(
    prefix: &str,
    profiles: &BTreeMap<String, AgentProfile>,
) -> String {
    if profiles.is_empty() {
        format!("{prefix} (no profiles configured)")
    } else {
        let available = profiles
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{prefix} (available profiles: {available})")
    }
}

/// Resolves a `@<role>` model alias across ordered `role_layers` (highest precedence first).
///
/// Strings that do not start with `@` are returned unchanged. Chained role aliases (`@a -> @b`)
/// are followed until a non-role target is reached, returning [`ModelRoleError::Cycle`] on loops
/// and [`ModelRoleError::UnknownRole`] on missing roles.
pub fn resolve_model_role<'a>(
    target: &'a str,
    role_layers: &[&'a BTreeMap<String, String>],
) -> Result<&'a str, ModelRoleError> {
    let mut current = target.trim();
    if !current.starts_with('@') {
        return Ok(target);
    }

    let mut visited: Vec<&'a str> = Vec::new();
    while let Some(raw_role) = current.strip_prefix('@') {
        let role = raw_role.trim();
        if role.is_empty() {
            return Err(ModelRoleError::EmptyRole);
        }
        if let Some(cycle_start) = visited.iter().position(|&seen| seen == role) {
            let mut chain: Vec<String> = visited[cycle_start..]
                .iter()
                .map(|name| format!("@{name}"))
                .collect();
            chain.push(format!("@{role}"));
            return Err(ModelRoleError::Cycle { chain });
        }
        visited.push(role);

        let next = role_layers
            .iter()
            .find_map(|layer| layer.get(role).map(String::as_str));
        let Some(resolved) = next else {
            let available: Vec<String> = role_layers
                .iter()
                .flat_map(|layer| layer.keys().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            return Err(ModelRoleError::UnknownRole {
                role: role.to_owned(),
                available,
            });
        };
        let trimmed = resolved.trim();
        if trimmed.is_empty() {
            return Err(ModelRoleError::EmptyRole);
        }
        current = trimmed;
    }

    Ok(current)
}

/// Errors produced while reading or parsing an [`AgentProfile`] file.
#[derive(Debug, Error)]
pub enum ProfileError {
    /// Underlying filesystem I/O error.
    #[error("failed to read profile file {path}: {source}")]
    Io {
        /// Path to the unreadable profile file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Markdown profile file did not begin with a `---` YAML frontmatter block.
    #[error("missing YAML frontmatter in {path}")]
    MissingFrontmatter {
        /// Path to the profile file.
        path: PathBuf,
    },

    /// Markdown frontmatter was unclosed, malformed, or contained invalid field values.
    #[error("malformed YAML frontmatter in {path}: {reason}")]
    MalformedFrontmatter {
        /// Path to the profile file.
        path: PathBuf,
        /// Description of the parse or validation failure.
        reason: String,
    },
}

/// Reads and parses a Markdown [`AgentProfile`] from `path`, returning `(name, profile)`.
fn parse_profile_file(path: &Path) -> Result<(String, AgentProfile), ProfileError> {
    let content = crate::read_regular_to_string(path).map_err(|source| ProfileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_profile_content(path, &content)
}

/// Parses a Markdown [`AgentProfile`] from YAML frontmatter and body `content`.
///
/// Uses the trimmed frontmatter `name` as the profile key, or `path.file_stem()` when absent.
/// Unknown frontmatter keys are ignored and logged at debug level.
fn parse_profile_content(
    path: &Path,
    content: &str,
) -> Result<(String, AgentProfile), ProfileError> {
    let (parsed, unknown_keys) = frontmatter::parse_for_keys_with_maps(
        content,
        KNOWN_FRONTMATTER_KEYS,
        MAP_FRONTMATTER_KEYS,
    )
    .map_err(|err| match err {
        FrontmatterError::Missing => ProfileError::MissingFrontmatter {
            path: path.to_path_buf(),
        },

        FrontmatterError::Malformed(reason) => ProfileError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason,
        },
    })?;

    for key in &unknown_keys {
        tracing::debug!(
            path = %path.display(),
            key = %key,
            "ignoring unknown profile frontmatter key"
        );
    }

    if let Some(key) = parsed.first_unexpected_list_key(LIST_FRONTMATTER_KEYS) {
        return Err(ProfileError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason: format!("frontmatter key `{key}` must be a scalar value"),
        });
    }

    let name = optional_trimmed(&parsed, "name")
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::trim)
                .filter(|stem| !stem.is_empty())
                .map(str::to_owned)
        })
        .ok_or_else(|| ProfileError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason: "profile name missing from frontmatter and filename".to_owned(),
        })?;

    let description = optional_trimmed(&parsed, "description");
    let model = optional_trimmed(&parsed, "model");
    let model_roles = parse_frontmatter_model_roles(path, &parsed)?;

    let reasoning_effort = optional_trimmed(&parsed, "reasoning_effort")
        .map(|raw| {
            ReasoningEffort::from_str(&raw).map_err(|reason| ProfileError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason,
            })
        })
        .transpose()?;

    let body = parsed.body.replace("\r\n", "\n");
    let trimmed_body = body.trim();
    let system_prompt = (!trimmed_body.is_empty()).then(|| trimmed_body.to_owned());

    let skills = parsed.get_string_list("skills").unwrap_or_default();
    let tools = parsed.get_string_list("tools");
    let sections = parsed.get_string_list("sections");
    let exclude_sections = parsed
        .get_string_list("exclude_sections")
        .unwrap_or_default();

    let read_only = match optional_trimmed(&parsed, "read_only").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => {
            return Err(ProfileError::MalformedFrontmatter {
                path: path.to_path_buf(),
                reason: format!("invalid read_only `{other}`: expected `true` or `false`"),
            });
        }
    };

    let max_turns = parse_frontmatter_max_turns(path, &parsed)?;

    Ok((
        name,
        AgentProfile {
            description,
            model,
            model_roles,
            reasoning_effort,
            system_prompt,
            skills,
            tools,
            sections,
            exclude_sections,
            read_only,
            max_turns,
        },
    ))
}

fn parse_frontmatter_model_roles(
    path: &Path,
    parsed: &Frontmatter<'_>,
) -> Result<BTreeMap<String, String>, ProfileError> {
    if parsed.fields.contains_key("model_roles") || parsed.lists.contains_key("model_roles") {
        return Err(ProfileError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason: "frontmatter key `model_roles` must be a YAML mapping".to_owned(),
        });
    }
    parsed
        .get_map("model_roles")
        .cloned()
        .map(normalize_model_roles)
        .transpose()
        .map_err(|reason| ProfileError::MalformedFrontmatter {
            path: path.to_path_buf(),
            reason,
        })
        .map(Option::unwrap_or_default)
}

fn parse_frontmatter_max_turns(
    path: &Path,
    parsed: &Frontmatter<'_>,
) -> Result<Option<usize>, ProfileError> {
    optional_trimmed(parsed, "max_turns")
        .map(|raw| {
            raw.parse::<i64>()
                .ok()
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v >= 1)
                .ok_or_else(|| {
                    let max_turns_limit = i64::MAX;
                    ProfileError::MalformedFrontmatter {
                        path: path.to_path_buf(),
                        reason: format!(
                            "invalid max_turns `{raw}`: expected an integer in 1..={max_turns_limit}"
                        ),
                    }
                })
        })
        .transpose()
}

/// Discovers non-hidden `*.toml` and `*.md` profile files inside `dir`.
///
/// Scans `*.toml` files first and `*.md` files second, each sorted by filename, so Markdown
/// overrides TOML on key collisions within the same directory. Symlinks to regular files are
/// followed, and missing directories or malformed files are skipped with warnings.
#[must_use]
pub fn discover_profiles_in_dir(dir: &Path) -> BTreeMap<String, AgentProfile> {
    let Ok(entries) = load_profiles_in_dir::<std::convert::Infallible>(
        dir,
        |dir, err| {
            tracing::warn!(
                dir = %dir.display(),
                error = %err,
                "failed to read profiles directory"
            );
            Ok(())
        },
        |path, err| {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "skipping unreadable profile file"
            );
            Ok(())
        },
        |path, err| {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "skipping invalid TOML profile file"
            );
            Ok(())
        },
        |path, err| {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "skipping invalid Markdown profile file"
            );
            Ok(())
        },
    );

    let mut profiles = BTreeMap::new();
    for (name, profile, _path) in entries {
        profiles.insert(name, profile);
    }
    profiles
}

pub(super) fn load_profiles_in_dir<E>(
    dir: &Path,
    on_dir_err: impl FnMut(&Path, std::io::Error) -> Result<(), E>,
    on_file_err: impl FnMut(&Path, std::io::Error) -> Result<(), E>,
    mut on_toml_err: impl FnMut(&Path, ConfigError) -> Result<(), E>,
    mut on_md_err: impl FnMut(&Path, ProfileError) -> Result<(), E>,
) -> Result<Vec<(String, AgentProfile, PathBuf)>, E> {
    let files = list_regular_files_with_extensions(dir, &["toml", "md"], on_dir_err, on_file_err)?;

    let (toml_files, md_files): (Vec<_>, Vec<_>) = files.into_iter().partition(|path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    });

    let mut loaded = Vec::with_capacity(toml_files.len() + md_files.len());

    for path in toml_files {
        let Some(stem) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty())
        else {
            continue;
        };
        match read_toml_file::<AgentProfile>(&path) {
            Ok(profile) => loaded.push((stem.to_owned(), profile, path)),
            Err(err) => on_toml_err(&path, err)?,
        }
    }

    for path in md_files {
        match parse_profile_file(&path) {
            Ok((name, profile)) => loaded.push((name, profile, path)),
            Err(err) => on_md_err(&path, err)?,
        }
    }

    Ok(loaded)
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn normalize_string_list(items: Vec<String>) -> Vec<String> {
    items
        .into_iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect()
}

pub(super) fn deserialize_model_roles<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
    normalize_model_roles(raw).map_err(de::Error::custom)
}

fn normalize_model_roles(
    roles: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut normalized = BTreeMap::new();
    for (raw_key, raw_target) in roles {
        let key = raw_key.trim().trim_start_matches('@').trim();
        let target = raw_target.trim();
        if key.is_empty() {
            return Err("model_roles key must not be empty".to_owned());
        }
        if target.is_empty() {
            return Err(format!("model_roles.{key} must not be empty"));
        }
        normalized.insert(key.to_owned(), target.to_owned());
    }
    Ok(normalized)
}

fn optional_trimmed(parsed: &Frontmatter<'_>, key: &str) -> Option<String> {
    parsed
        .get(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use indoc::{formatdoc, indoc};
    use tempfile::tempdir;

    use super::*;
    use crate::config::Config;
    use crate::test_support::TEST_MODEL;

    #[test]
    fn toml_profile_deserializes_string_shorthand_and_full_table() {
        let raw = formatdoc! {r#"
            [profiles]
            fast = "  {TEST_MODEL}  "

            [profiles.reviewer]
            description = "  Read-only reviewer  "
            model = "  smart  "
            reasoning_effort = "high"
            system_prompt = "  Review carefully.  "
            skills = ["rust", " ", "security"]
            tools = ["read", " ", "grep"]
            sections = ["instructions", " ", "skills"]
            exclude_sections = ["mcp", " "]
            read_only = true
            max_turns = 6

            [profiles.reviewer.model_roles]
            mini = " provider/fast "
            "@prose" = "provider/prose"

            [profiles.empty_tools]
            description = "   "
            model = " "
            system_prompt = ""
            tools = []
        "#};

        let cfg = Config::from_toml(&raw).expect("parse profiles");
        assert_eq!(
            cfg.profile("fast"),
            Some(&AgentProfile {
                model: Some(TEST_MODEL.to_owned()),
                ..AgentProfile::default()
            })
        );
        assert_eq!(
            cfg.profile("reviewer"),
            Some(&AgentProfile {
                description: Some("Read-only reviewer".to_owned()),
                model: Some("smart".to_owned()),
                model_roles: BTreeMap::from([
                    ("mini".to_owned(), "provider/fast".to_owned()),
                    ("prose".to_owned(), "provider/prose".to_owned()),
                ]),
                reasoning_effort: Some(ReasoningEffort::High),
                system_prompt: Some("Review carefully.".to_owned()),
                skills: vec!["rust".to_owned(), "security".to_owned()],
                tools: Some(vec!["read".to_owned(), "grep".to_owned()]),
                sections: Some(vec!["instructions".to_owned(), "skills".to_owned()]),
                exclude_sections: vec!["mcp".to_owned()],
                read_only: true,
                max_turns: Some(6),
            })
        );
        assert_eq!(
            cfg.profile("empty_tools"),
            Some(&AgentProfile {
                tools: Some(Vec::new()),
                ..AgentProfile::default()
            })
        );

        let serialized =
            toml::Value::try_from(cfg.profile("reviewer").unwrap()).expect("serialize profile");
        let round_trip: AgentProfile = serialized.try_into().expect("round-trip profile");
        assert_eq!(&round_trip, cfg.profile("reviewer").unwrap());
    }

    #[test]
    fn toml_profile_rejects_empty_shorthand_zero_max_turns_and_unknown_fields() {
        let cases = [
            (
                "blank string",
                indoc! {r#"
                    [profiles]
                    fast = "   "
                "#},
            ),
            (
                "zero max_turns",
                indoc! {"
                    [profiles.bad]
                    max_turns = 0
                "},
            ),
            (
                "unknown field",
                indoc! {"
                    [profiles.bad]
                    unknown_key = true
                "},
            ),
        ];

        for (label, raw) in cases {
            assert!(Config::from_toml(raw).is_err(), "case `{label}`");
        }

        let dir = tempdir().unwrap();
        let secret = "sk-synthetic-profile-schema-sentinel-33333";
        let bad_profile = dir.path().join("bad.toml");
        std::fs::write(
            &bad_profile,
            formatdoc! {r#"
                model = "fast"
                tools = "helper --token {secret}"
            "#},
        )
        .unwrap();

        let err =
            read_toml_file::<AgentProfile>(&bad_profile).expect_err("wrong tools type must fail");
        let display = err.to_string();
        assert!(matches!(err, ConfigError::ParseFile { .. }));
        assert!(
            display.contains("line 2, column ")
                && display.contains(r#"string "<redacted>""#)
                && display.contains("expected a sequence"),
            "expected redacted TOML profile error: {display}"
        );
        assert!(
            !display.contains(secret) && !format!("{err:?}").contains(secret),
            "TOML profile error leaked credential: {display}"
        );
    }

    #[test]
    fn markdown_profile_parses_fields_csv_and_stem_fallback() {
        let full = indoc! {"
            ---
            name: explorer
            description: Fast codebase explorer
            model: fast
            reasoning_effort: low
            skills:
              - rust
              - architecture
            tools:
              - read
              - grep
            read_only: true
            max_turns: 8
            ---

            Inspect files carefully.\r\nKeep notes concise.
        "};
        let (name, parsed) =
            parse_profile_content(Path::new("ignored.md"), full).expect("parse full md profile");
        assert_eq!(name, "explorer");
        assert_eq!(
            parsed.description.as_deref(),
            Some("Fast codebase explorer")
        );
        assert_eq!(parsed.model.as_deref(), Some("fast"));
        assert_eq!(parsed.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(
            parsed.system_prompt.as_deref(),
            Some("Inspect files carefully.\nKeep notes concise.")
        );
        assert_eq!(
            parsed.skills,
            vec!["rust".to_owned(), "architecture".to_owned()]
        );
        assert_eq!(
            parsed.tools,
            Some(vec!["read".to_owned(), "grep".to_owned()])
        );
        assert!(parsed.read_only);
        assert_eq!(parsed.max_turns, Some(8));

        let csv = indoc! {"
            ---
            tools: read, edit
            skills: rust, testing
            ---
        "};
        let (stem_name, parsed_csv) =
            parse_profile_content(Path::new("coder.md"), csv).expect("parse stem fallback");
        assert_eq!(stem_name, "coder");
        assert_eq!(
            parsed_csv.tools,
            Some(vec!["read".to_owned(), "edit".to_owned()])
        );
        assert_eq!(
            parsed_csv.skills,
            vec!["rust".to_owned(), "testing".to_owned()]
        );
        assert_eq!(parsed_csv.system_prompt, None);
    }

    #[test]
    fn markdown_profile_honors_empty_tools_as_empty_allowlist() {
        let empty_cases = [
            (
                "empty string",
                indoc! {r#"
                    ---
                    tools: ""
                    ---
                "#},
            ),
            (
                "whitespace string",
                indoc! {r#"
                    ---
                    tools: "   "
                    ---
                "#},
            ),
            (
                "bare null key",
                indoc! {"
                    ---
                    tools:
                    ---
                "},
            ),
            (
                "empty sequence",
                indoc! {"
                    ---
                    tools: []
                    ---
                "},
            ),
        ];

        for (label, doc) in empty_cases {
            let (_, parsed) = parse_profile_content(Path::new("locked.md"), doc)
                .unwrap_or_else(|err| panic!("case `{label}` failed: {err}"));
            assert_eq!(parsed.tools, Some(Vec::new()), "case `{label}`");
        }

        let (_, unrestricted) = parse_profile_content(
            Path::new("open.md"),
            indoc! {"
                ---
                model: fast
                ---
            "},
        )
        .expect("parse profile without tools key");
        assert_eq!(unrestricted.tools, None);
    }

    #[test]
    fn markdown_profile_ignores_unknown_keys_including_nested_yaml() {
        let doc = indoc! {"
            ---
            name: portable-reviewer
            description: Portable agent profile
            model: fast
            tools: [read, grep]
            read_only: true
            max_turns: 4
            color: cyan
            profile: legacy
            hooks:
              PreToolUse:
                - matcher: Bash
                  command: echo check
            mcpServers:
              docs:
                command: npx
                args: [-y, mcp-docs]
            ---

            Review carefully.
        "};

        let (name, parsed) = parse_profile_content(Path::new("portable.md"), doc)
            .expect("parse profile with unknown keys");

        assert_eq!(name, "portable-reviewer");
        assert_eq!(
            parsed.description.as_deref(),
            Some("Portable agent profile")
        );
        assert_eq!(parsed.model.as_deref(), Some("fast"));
        assert_eq!(
            parsed.tools,
            Some(vec!["read".to_owned(), "grep".to_owned()])
        );
        assert!(parsed.read_only);
        assert_eq!(parsed.max_turns, Some(4));
        assert_eq!(parsed.system_prompt.as_deref(), Some("Review carefully."));
    }

    #[test]
    fn markdown_profile_rejects_invalid_values() {
        let cases = [
            ("missing frontmatter", "just body"),
            (
                "list on scalar key",
                indoc! {"
                    ---
                    model:
                      - a
                    ---
                "},
            ),
            (
                "nested mapping on known key",
                indoc! {"
                    ---
                    model:
                      primary: fast
                    ---
                "},
            ),
            (
                "invalid reasoning_effort",
                indoc! {"
                    ---
                    reasoning_effort: turbo
                    ---
                "},
            ),
            (
                "zero max_turns",
                indoc! {"
                    ---
                    max_turns: 0
                    ---
                "},
            ),
            (
                "max_turns exceeds i64::MAX",
                indoc! {"
                    ---
                    max_turns: 9223372036854775808
                    ---
                "},
            ),
            (
                "invalid read_only",
                indoc! {"
                    ---
                    read_only: maybe
                    ---
                "},
            ),
        ];

        for (label, doc) in cases {
            assert!(
                parse_profile_content(Path::new("bad.md"), doc).is_err(),
                "case `{label}`"
            );
        }
    }

    #[test]
    fn discover_profiles_in_dir_orders_md_over_toml_follows_symlinks_and_skips_bad_files() {
        let dir = tempdir().unwrap();
        let profiles_dir = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles_dir).unwrap();

        std::fs::write(
            profiles_dir.join("shared.toml"),
            indoc! {r#"
                model = "from-toml"
                description = "TOML version"
            "#},
        )
        .unwrap();
        std::fs::write(
            profiles_dir.join("shared.md"),
            indoc! {"
                ---
                model: from-md
                description: Markdown version
                ---
                Body from md.
            "},
        )
        .unwrap();
        std::fs::write(profiles_dir.join("toml-only.toml"), "model = \"only\"\n").unwrap();
        std::fs::write(
            profiles_dir.join(".hidden.md"),
            indoc! {"
                ---
                model: nope
                ---
            "},
        )
        .unwrap();
        std::fs::write(profiles_dir.join("broken.md"), "no frontmatter").unwrap();
        std::fs::write(profiles_dir.join("broken.toml"), "max_turns = 0\n").unwrap();
        std::fs::write(profiles_dir.join("notes.txt"), "ignored").unwrap();

        let symlink_target = dir.path().join("linked-target.md");
        std::fs::write(
            &symlink_target,
            indoc! {"
                ---
                name: linked
                description: Via symlink
                ---
            "},
        )
        .unwrap();
        std::os::unix::fs::symlink(&symlink_target, profiles_dir.join("linked.md")).unwrap();

        let discovered = discover_profiles_in_dir(&profiles_dir);
        assert_eq!(discovered["shared"].model.as_deref(), Some("from-md"));
        assert_eq!(
            discovered["shared"].description.as_deref(),
            Some("Markdown version")
        );
        assert_eq!(discovered["toml-only"].model.as_deref(), Some("only"));
        assert!(!discovered.contains_key("hidden"));
        assert!(!discovered.contains_key("broken"));
        assert_eq!(
            discovered["linked"].description.as_deref(),
            Some("Via symlink")
        );

        assert!(discover_profiles_in_dir(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn markdown_profile_parses_sections_exclude_sections_and_model_roles() {
        let doc = indoc! {"
            ---
            name: writing
            model: '@prose'
            model_roles:
              prose: writer-model
              mini: fast-model
            sections:
              - skills
            exclude_sections:
              - instructions
              - mcp
            ---
            Write clearly in {{cwd}} with {{model}}.
        "};

        let (name, parsed) =
            parse_profile_content(Path::new("writing.md"), doc).expect("parse writing profile");

        assert_eq!(name, "writing");
        assert_eq!(parsed.model.as_deref(), Some("@prose"));
        assert_eq!(
            parsed.model_roles,
            BTreeMap::from([
                ("mini".to_owned(), "fast-model".to_owned()),
                ("prose".to_owned(), "writer-model".to_owned()),
            ])
        );
        assert_eq!(parsed.sections, Some(vec!["skills".to_owned()]));
        assert_eq!(
            parsed.exclude_sections,
            vec!["instructions".to_owned(), "mcp".to_owned()]
        );

        let bad_roles = indoc! {"
            ---
            name: bad
            model_roles: not-a-map
            ---
        "};
        assert!(parse_profile_content(Path::new("bad.md"), bad_roles).is_err());
    }

    #[test]
    fn resolve_model_role_precedence_chaining_and_errors() {
        let base = BTreeMap::from([
            ("mini".to_owned(), "provider/fast".to_owned()),
            ("flagship".to_owned(), "provider/big".to_owned()),
            ("alias".to_owned(), "@mini".to_owned()),
            ("loop_a".to_owned(), "@loop_b".to_owned()),
            ("loop_b".to_owned(), "@loop_a".to_owned()),
            ("self_loop".to_owned(), "@self_loop".to_owned()),
        ]);
        let active = BTreeMap::from([("mini".to_owned(), "provider/profile-fast".to_owned())]);

        assert_eq!(
            resolve_model_role("plain-model", &[&active, &base]),
            Ok("plain-model")
        );
        assert_eq!(
            resolve_model_role("@mini", &[&active, &base]),
            Ok("provider/profile-fast")
        );
        assert_eq!(
            resolve_model_role("@flagship", &[&active, &base]),
            Ok("provider/big")
        );
        assert_eq!(
            resolve_model_role("@alias", &[&active, &base]),
            Ok("provider/profile-fast")
        );
        assert_eq!(resolve_model_role("@alias", &[&base]), Ok("provider/fast"));
        assert_eq!(
            resolve_model_role("@", &[&active, &base]),
            Err(ModelRoleError::EmptyRole)
        );
        assert!(matches!(
            resolve_model_role("@missing", &[&active, &base]),
            Err(ModelRoleError::UnknownRole { ref role, ref available })
                if role == "missing" && available.contains(&"mini".to_owned())
        ));
        assert_eq!(
            resolve_model_role("@loop_a", &[&base]),
            Err(ModelRoleError::Cycle {
                chain: vec![
                    "@loop_a".to_owned(),
                    "@loop_b".to_owned(),
                    "@loop_a".to_owned(),
                ],
            })
        );
        assert_eq!(
            resolve_model_role("@self_loop", &[&base]),
            Err(ModelRoleError::Cycle {
                chain: vec!["@self_loop".to_owned(), "@self_loop".to_owned()],
            })
        );

        let normalized = Config::from_toml(indoc! {r#"
            [model_roles]
            " @mini " = " provider/fast "
        "#})
        .expect("parse normalized top-level model_roles");
        assert_eq!(
            normalized.model_roles,
            BTreeMap::from([("mini".to_owned(), "provider/fast".to_owned())])
        );
        assert!(
            Config::from_toml(indoc! {r#"
                [model_roles]
                mini = "   "
            "#})
            .is_err()
        );
        assert!(
            Config::from_toml(indoc! {r#"
                [model_roles]
                "@" = "provider/fast"
            "#})
            .is_err()
        );
    }
}
