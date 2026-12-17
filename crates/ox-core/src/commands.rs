//! Shared slash-command metadata, headless catalog, and parser for `ox-tui` and `ox-acp`.

use std::collections::{BTreeMap, HashSet};
use std::str::FromStr as _;

use crate::permissions::SessionMode;
use crate::plugin::{PluginCommand, PluginCommandArg, PluginManager};
use crate::skills::SkillRegistry;

/// Scheduling class for a slash command when a turn is already in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandExecution {
    /// Read-only inspection, panel commands, and live session configuration that execute
    /// immediately even while a turn is in flight, without mutating LLM history.
    Immediate,
    /// History-mutating or LLM-driving commands that serialize FIFO behind any active turn.
    Queued,
    /// Destructive TUI-only session transitions that require an idle session.
    IdleOnly,
}

/// Origin of a registered slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    BuiltIn,
    Skill,
    /// Carries the owning plugin name.
    Plugin(String),
}

/// Declarative specification for a slash command shared across frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    pub description: String,
    pub usage: Option<String>,
    pub source: CommandSource,
    pub execution: CommandExecution,
}

/// Static definition of a built-in command supported by both TUI and headless frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCommandMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub usage: Option<&'static str>,
    pub execution: CommandExecution,
}

impl BuiltinCommandMeta {
    /// Converts this static metadata into an owned [`CommandSpec`].
    #[must_use]
    pub fn to_spec(self) -> CommandSpec {
        CommandSpec {
            name: self.name.to_owned(),
            description: self.description.to_owned(),
            usage: self.usage.map(str::to_owned),
            source: CommandSource::BuiltIn,
            execution: self.execution,
        }
    }
}

/// Built-in `/compact` command metadata.
pub const BUILTIN_COMPACT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "compact",
    description: "Compact conversation history ([focus])",
    usage: Some("[focus]"),
    execution: CommandExecution::Queued,
};

/// Built-in `/context` command metadata.
pub const BUILTIN_CONTEXT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "context",
    description: "Show current context window token breakdown",
    usage: None,
    execution: CommandExecution::Immediate,
};

/// Built-in `/doctor` command metadata.
pub const BUILTIN_DOCTOR: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "doctor",
    description: "Run offline environment, config, and plugin diagnostics",
    usage: None,
    execution: CommandExecution::Immediate,
};

/// Built-in `/effort` command metadata.
pub const BUILTIN_EFFORT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "effort",
    description: "Select or set reasoning effort level",
    usage: Some("[level]"),
    execution: CommandExecution::Immediate,
};

/// Built-in `/mode` command metadata.
pub const BUILTIN_MODE: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "mode",
    description: "Switch session mode or open mode picker with active hooks and guard rules",
    usage: Some("[auto|plan|manual|yolo]"),
    execution: CommandExecution::Immediate,
};

/// Built-in `/model` command metadata.
pub const BUILTIN_MODEL: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "model",
    description: "Switch active model (or open model picker)",
    usage: Some("[name]"),
    execution: CommandExecution::Immediate,
};

const HEADLESS_BUILTINS: &[BuiltinCommandMeta] = &[
    BUILTIN_COMPACT,
    BUILTIN_CONTEXT,
    BUILTIN_DOCTOR,
    BUILTIN_EFFORT,
    BUILTIN_MODE,
    BUILTIN_MODEL,
];

/// Parsed headless slash-command action for ACP and other non-TUI frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessCommandAction {
    Compact {
        focus: Option<String>,
    },
    Context,
    Mode(Option<SessionMode>),
    Model(Option<String>),
    Effort(Option<String>),
    Doctor,
    Skill {
        name: String,
        args: String,
    },
    Plugin {
        plugin_name: String,
        command_name: String,
        args: String,
    },
}

impl HeadlessCommandAction {
    /// Returns the static scheduling class for this command.
    ///
    /// Plugin commands return [`CommandExecution::Immediate`] so the caller can invoke the plugin
    /// and handle `Markdown` / `System` outputs immediately while queuing `Prompt` outputs behind
    /// any active turn.
    #[must_use]
    pub const fn execution(&self) -> CommandExecution {
        match self {
            Self::Context | Self::Mode(_) | Self::Model(_) | Self::Effort(_) | Self::Doctor => {
                CommandExecution::Immediate
            }
            Self::Compact { .. } | Self::Skill { .. } => CommandExecution::Queued,
            Self::Plugin { .. } => CommandExecution::Immediate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogEntryKind {
    BuiltIn(&'static str),
    Skill {
        name: String,
    },
    Plugin {
        plugin_name: String,
        command_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogEntry {
    spec: CommandSpec,
    kind: CatalogEntryKind,
}

/// Deterministic (`BTreeMap`-ordered) catalog of headless built-ins, skills, and plugin commands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadlessCommandCatalog {
    entries: BTreeMap<String, CatalogEntry>,
}

impl HeadlessCommandCatalog {
    /// Builds a headless command catalog from the built-in command set, `user_invocable` skills,
    /// and plugin command lists.
    #[must_use]
    pub fn build(
        has_doctor: bool,
        skills: Option<&SkillRegistry>,
        plugin_commands: &[(String, Vec<PluginCommand>)],
    ) -> Self {
        let mut catalog = Self::default();

        for &meta in HEADLESS_BUILTINS {
            if meta.name == BUILTIN_DOCTOR.name && !has_doctor {
                continue;
            }
            catalog.entries.insert(
                meta.name.to_owned(),
                CatalogEntry {
                    spec: meta.to_spec(),
                    kind: CatalogEntryKind::BuiltIn(meta.name),
                },
            );
        }

        if let Some(skills) = skills {
            for skill in skills.user_invocable() {
                if catalog.entries.contains_key(&skill.name) {
                    continue;
                }
                catalog.entries.insert(
                    skill.name.clone(),
                    CatalogEntry {
                        spec: CommandSpec {
                            name: skill.name.clone(),
                            description: skill.description.clone(),
                            usage: None,
                            source: CommandSource::Skill,
                            execution: CommandExecution::Queued,
                        },
                        kind: CatalogEntryKind::Skill {
                            name: skill.name.clone(),
                        },
                    },
                );
            }
        }

        for (plugin_name, commands) in plugin_commands {
            if commands.is_empty() {
                continue;
            }
            let plugin_ns = normalize_plugin_namespace(plugin_name);
            if plugin_ns.is_empty() {
                tracing::warn!(
                    plugin = %plugin_name,
                    "skipping plugin commands with empty namespace"
                );
                continue;
            }

            let mut seen_in_plugin = HashSet::new();
            for cmd in commands {
                let Some(qualified) = qualify_plugin_command(plugin_name, &plugin_ns, &cmd.name)
                else {
                    continue;
                };
                if !seen_in_plugin.insert(qualified.clone()) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate command declaration in plugin"
                    );
                    continue;
                }
                if catalog.entries.contains_key(&qualified) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate qualified plugin command"
                    );
                    continue;
                }
                let usage = format_command_usage(&cmd.arguments);
                catalog.entries.insert(
                    qualified.clone(),
                    CatalogEntry {
                        spec: CommandSpec {
                            name: qualified,
                            description: cmd.description.clone(),
                            usage,
                            source: CommandSource::Plugin(plugin_name.clone()),
                            execution: CommandExecution::Queued,
                        },
                        kind: CatalogEntryKind::Plugin {
                            plugin_name: plugin_name.clone(),
                            command_name: cmd.name.clone(),
                        },
                    },
                );
            }
        }

        catalog
    }

    /// Returns all cataloged command specifications in deterministic alphabetical order.
    #[must_use]
    pub fn specs(&self) -> Vec<&CommandSpec> {
        self.entries.values().map(|entry| &entry.spec).collect()
    }

    fn resolve(&self, name: &str) -> Result<Option<&CatalogEntry>, String> {
        if let Some(entry) = self.entries.get(name) {
            return Ok(Some(entry));
        }

        if name.is_empty() || name.contains(':') {
            return Ok(None);
        }

        let matches: Vec<&CatalogEntry> = self
            .entries
            .values()
            .filter(|entry| {
                matches!(entry.spec.source, CommandSource::Plugin(_))
                    && entry
                        .spec
                        .name
                        .split_once(':')
                        .is_some_and(|(_, suffix)| suffix == name)
            })
            .collect();

        match matches.as_slice() {
            [single] => Ok(Some(single)),
            [] => Ok(None),
            many => {
                let list = many
                    .iter()
                    .map(|entry| format!("/{}", entry.spec.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!("Ambiguous command `/{name}`, matches: {list}."))
            }
        }
    }
}

/// Parses `input` against `catalog`, matching only cataloged built-ins, skills, and plugin commands.
///
/// Uncataloged leading slashes (such as `/Users/foo/bar` or `/tmp/test`) return `None` so callers
/// forward them to the LLM untouched.
#[must_use]
pub fn parse_headless_command(
    catalog: &HeadlessCommandCatalog,
    input: &str,
) -> Option<Result<HeadlessCommandAction, String>> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(cmd, tail)| (cmd, tail.trim()));

    if name.is_empty() {
        return None;
    }

    let entry = match catalog.resolve(name) {
        Ok(Some(entry)) => entry,
        Ok(None) => return None,
        Err(err) => return Some(Err(err)),
    };

    Some(match &entry.kind {
        CatalogEntryKind::BuiltIn("compact") => Ok(HeadlessCommandAction::Compact {
            focus: (!args.is_empty()).then(|| args.to_owned()),
        }),

        CatalogEntryKind::BuiltIn("context") => Ok(HeadlessCommandAction::Context),

        CatalogEntryKind::BuiltIn("doctor") => {
            if args.is_empty() {
                Ok(HeadlessCommandAction::Doctor)
            } else {
                Err("usage: /doctor".to_owned())
            }
        }

        CatalogEntryKind::BuiltIn("effort") => Ok(HeadlessCommandAction::Effort(
            (!args.is_empty()).then(|| args.to_owned()),
        )),

        CatalogEntryKind::BuiltIn("mode") => {
            if args.is_empty() {
                Ok(HeadlessCommandAction::Mode(None))
            } else {
                SessionMode::from_str(args).map(|mode| HeadlessCommandAction::Mode(Some(mode)))
            }
        }

        CatalogEntryKind::BuiltIn("model") => Ok(HeadlessCommandAction::Model(
            (!args.is_empty()).then(|| args.to_owned()),
        )),

        CatalogEntryKind::BuiltIn(other) => {
            Err(format!("unsupported headless built-in `/{other}`"))
        }

        CatalogEntryKind::Skill { name } => Ok(HeadlessCommandAction::Skill {
            name: name.clone(),
            args: args.to_owned(),
        }),

        CatalogEntryKind::Plugin {
            plugin_name,
            command_name,
        } => Ok(HeadlessCommandAction::Plugin {
            plugin_name: plugin_name.clone(),
            command_name: command_name.clone(),
            args: args.to_owned(),
        }),
    })
}

/// Queries live commands from every plugin in `plugins` via `command/list`, falling back to each
/// plugin's static manifest declarations when `command/list` fails or is unsupported.
pub async fn collect_plugin_commands(plugins: &PluginManager) -> Vec<(String, Vec<PluginCommand>)> {
    let mut collected = Vec::with_capacity(plugins.plugins().len());
    for client in plugins.plugins() {
        let manifest = client.manifest();
        if manifest.commands.is_empty() {
            continue;
        }
        let name = manifest.name.clone();
        let commands = match client.list_commands().await {
            Ok(commands) => commands,
            Err(err) => {
                tracing::debug!(
                    plugin = %name,
                    error = %err,
                    "command/list failed, falling back to manifest commands"
                );
                manifest.commands.clone()
            }
        };
        collected.push((name, commands));
    }
    collected
}

/// Normalizes a plugin manifest name into a slash-command namespace prefix.
#[must_use]
pub fn normalize_plugin_namespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join("-")
}

/// Qualifies `raw_cmd` under `plugin_ns`, returning `None` when the name is empty or malformed.
#[must_use]
pub fn qualify_plugin_command(plugin_name: &str, plugin_ns: &str, raw_cmd: &str) -> Option<String> {
    let norm_cmd = normalize_command_name(raw_cmd);
    if norm_cmd.is_empty() {
        tracing::warn!(
            plugin = %plugin_name,
            command = %raw_cmd,
            "skipping plugin command with empty name"
        );
        return None;
    }

    if let Some((ns, name)) = norm_cmd.split_once(':') {
        if ns.is_empty() || name.is_empty() {
            tracing::warn!(
                plugin = %plugin_name,
                command = %raw_cmd,
                "skipping plugin command with invalid qualified name"
            );
            return None;
        }
        Some(norm_cmd)
    } else {
        Some(format!("{plugin_ns}:{norm_cmd}"))
    }
}

/// Strips leading slashes and collapses whitespace into hyphens for command names.
#[must_use]
pub fn normalize_command_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Formats plugin command argument declarations into a `<required> [optional]` usage hint.
#[must_use]
pub fn format_command_usage(arguments: &[PluginCommandArg]) -> Option<String> {
    (!arguments.is_empty()).then(|| {
        arguments
            .iter()
            .map(|arg| {
                if arg.required {
                    format!("<{}>", arg.name)
                } else {
                    format!("[{}]", arg.name)
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    })
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use super::{
        CommandExecution, CommandSource, HeadlessCommandAction, HeadlessCommandCatalog,
        parse_headless_command,
    };
    use crate::permissions::SessionMode;
    use crate::plugin::{PluginCommand, PluginCommandArg};
    use crate::skills::{SKILL_FILENAME, SkillRegistry};

    fn plugin_cmd(name: &str, description: &str, args: Vec<PluginCommandArg>) -> PluginCommand {
        PluginCommand {
            name: name.to_owned(),
            description: description.to_owned(),
            default_keybinding: None,
            arguments: args,
        }
    }

    #[test]
    fn catalog_orders_builtins_skills_and_plugins_and_gates_doctor() {
        let dir = TempDir::new().expect("tempdir");
        let skill_dir = dir.path().join("review");
        std::fs::create_dir_all(&skill_dir).expect("mkdir");
        std::fs::write(
            skill_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: review
                description: Review a diff
                user-invocable: true
                ---
                Check for bugs.
            "},
        )
        .expect("write skill");
        let internal_dir = dir.path().join("internal");
        std::fs::create_dir_all(&internal_dir).expect("mkdir");
        std::fs::write(
            internal_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: internal
                description: Hidden skill
                user-invocable: false
                ---
                Hidden.
            "},
        )
        .expect("write hidden skill");
        let skills = SkillRegistry::discover(&[dir.path().to_path_buf()]);

        let plugins = vec![(
            "stats".to_owned(),
            vec![plugin_cmd(
                "summary",
                "Show usage summary",
                vec![PluginCommandArg {
                    name: "range".to_owned(),
                    description: None,
                    required: false,
                }],
            )],
        )];

        let without_doctor = HeadlessCommandCatalog::build(false, Some(&skills), &plugins);
        let names_without: Vec<&str> = without_doctor
            .specs()
            .into_iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(
            names_without,
            vec![
                "compact",
                "context",
                "effort",
                "mode",
                "model",
                "review",
                "stats:summary",
            ]
        );
        assert_eq!(
            parse_headless_command(&without_doctor, "/doctor"),
            None,
            "uncataloged /doctor must pass through when has_doctor is false"
        );

        let with_doctor = HeadlessCommandCatalog::build(true, Some(&skills), &plugins);
        let names_with: Vec<&str> = with_doctor
            .specs()
            .into_iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(
            names_with,
            vec![
                "compact",
                "context",
                "doctor",
                "effort",
                "mode",
                "model",
                "review",
                "stats:summary",
            ]
        );
        let plugin_spec = with_doctor
            .specs()
            .into_iter()
            .find(|spec| spec.name == "stats:summary")
            .expect("plugin spec");
        assert_eq!(plugin_spec.usage.as_deref(), Some("[range]"));
        assert_eq!(plugin_spec.source, CommandSource::Plugin("stats".into()));
    }

    #[test]
    fn parse_headless_command_handles_builtins_and_uncataloged_paths() {
        let catalog = HeadlessCommandCatalog::build(true, None, &[]);

        assert_eq!(parse_headless_command(&catalog, "hello world"), None);
        assert_eq!(parse_headless_command(&catalog, "/Users/foo/bar"), None);
        assert_eq!(parse_headless_command(&catalog, "/tmp/test.txt"), None);
        assert_eq!(parse_headless_command(&catalog, "/unknown arg"), None);
        assert_eq!(parse_headless_command(&catalog, "/"), None);

        assert_eq!(
            parse_headless_command(&catalog, "/compact"),
            Some(Ok(HeadlessCommandAction::Compact { focus: None }))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/compact keep errors"),
            Some(Ok(HeadlessCommandAction::Compact {
                focus: Some("keep errors".into()),
            }))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/context"),
            Some(Ok(HeadlessCommandAction::Context))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/doctor"),
            Some(Ok(HeadlessCommandAction::Doctor))
        );
        assert!(matches!(
            parse_headless_command(&catalog, "/doctor extra"),
            Some(Err(msg)) if msg.contains("usage: /doctor")
        ));
        assert_eq!(
            parse_headless_command(&catalog, "/mode"),
            Some(Ok(HeadlessCommandAction::Mode(None)))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/mode plan"),
            Some(Ok(HeadlessCommandAction::Mode(Some(SessionMode::Plan))))
        );
        assert!(matches!(
            parse_headless_command(&catalog, "/mode bogus"),
            Some(Err(_))
        ));
        assert_eq!(
            parse_headless_command(&catalog, "/model fast"),
            Some(Ok(HeadlessCommandAction::Model(Some("fast".into()))))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/effort high"),
            Some(Ok(HeadlessCommandAction::Effort(Some("high".into()))))
        );
        assert_eq!(
            HeadlessCommandAction::Context.execution(),
            CommandExecution::Immediate
        );
        assert_eq!(
            HeadlessCommandAction::Doctor.execution(),
            CommandExecution::Immediate
        );
        assert_eq!(
            HeadlessCommandAction::Compact { focus: None }.execution(),
            CommandExecution::Queued
        );
        assert_eq!(
            HeadlessCommandAction::Skill {
                name: "review".into(),
                args: String::new(),
            }
            .execution(),
            CommandExecution::Queued
        );
    }

    #[test]
    fn parse_headless_command_resolves_plugin_qualified_and_suffix_names() {
        let plugins = vec![
            (
                "alpha".to_owned(),
                vec![
                    plugin_cmd("unique", "Unique command", vec![]),
                    plugin_cmd("shared", "Shared A", vec![]),
                ],
            ),
            (
                "beta".to_owned(),
                vec![plugin_cmd("shared", "Shared B", vec![])],
            ),
        ];
        let catalog = HeadlessCommandCatalog::build(true, None, &plugins);

        assert_eq!(
            parse_headless_command(&catalog, "/alpha:unique arg1"),
            Some(Ok(HeadlessCommandAction::Plugin {
                plugin_name: "alpha".into(),
                command_name: "unique".into(),
                args: "arg1".into(),
            }))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/unique arg1"),
            Some(Ok(HeadlessCommandAction::Plugin {
                plugin_name: "alpha".into(),
                command_name: "unique".into(),
                args: "arg1".into(),
            }))
        );
        assert!(matches!(
            parse_headless_command(&catalog, "/shared"),
            Some(Err(msg))
                if msg.contains("Ambiguous command `/shared`")
                    && msg.contains("/alpha:shared")
                    && msg.contains("/beta:shared")
        ));
    }
}
