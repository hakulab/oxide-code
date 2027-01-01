//! Shared slash-command metadata, headless catalog, and parser for `ox-tui` and `ox-acp`.

use std::collections::{BTreeMap, HashSet};
use std::str::FromStr as _;
use std::sync::Arc;

use crate::permissions::SessionMode;
use crate::plugin::{PluginClient, PluginCommand, PluginCommandArg, PluginManager};
use crate::skills::SkillRegistry;

/// Scheduling class for a slash command when a turn is already in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandExecution {
    /// Read-only inspection, live session configuration, and plugin dispatch that execute
    /// immediately even while a turn is in flight, without mutating LLM history.
    Immediate,
    /// History-mutating or LLM-driving commands that serialize FIFO behind any active turn.
    Queued,
}

/// Authoritative invocation target for a plugin-backed slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandTarget {
    pub plugin: String,
    pub command: String,
}

/// Origin of a registered slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    BuiltIn,
    Skill,
    /// Carries the owning plugin and command invocation target.
    Plugin(PluginCommandTarget),
}

/// Declarative specification for a slash command shared across frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    pub description: String,
    pub usage: Option<String>,
    pub requires_args: bool,
    pub source: CommandSource,
    pub execution: CommandExecution,
}

impl CommandSpec {
    /// Returns the owning plugin target when this command is plugin-backed.
    #[must_use]
    pub const fn plugin_target(&self) -> Option<&PluginCommandTarget> {
        match &self.source {
            CommandSource::Plugin(target) => Some(target),
            CommandSource::BuiltIn | CommandSource::Skill => None,
        }
    }
}

/// Static definition of a built-in command supported by both TUI and headless frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCommandMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub usage: Option<&'static str>,
    pub requires_args: bool,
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
            requires_args: self.requires_args,
            source: CommandSource::BuiltIn,
            execution: self.execution,
        }
    }

    /// Formats a standard `usage: /<name>[ <usage>]` error message for invalid arguments.
    #[must_use]
    pub fn usage_error(self) -> String {
        match self.usage {
            Some(usage) => format!("usage: /{} {usage}", self.name),
            None => format!("usage: /{}", self.name),
        }
    }
}

/// Built-in `/compact` command metadata.
pub const BUILTIN_COMPACT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "compact",
    description: "Compact conversation history ([focus])",
    usage: Some("[focus]"),
    requires_args: false,
    execution: CommandExecution::Queued,
};

/// Built-in `/context` command metadata.
pub const BUILTIN_CONTEXT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "context",
    description: "Show current context window token breakdown",
    usage: None,
    requires_args: false,
    execution: CommandExecution::Immediate,
};

/// Built-in `/doctor` command metadata.
pub const BUILTIN_DOCTOR: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "doctor",
    description: "Run offline environment, config, and plugin diagnostics",
    usage: None,
    requires_args: false,
    execution: CommandExecution::Immediate,
};

/// Built-in `/effort` command metadata.
pub const BUILTIN_EFFORT: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "effort",
    description: "Select or set reasoning effort level",
    usage: Some("[level]"),
    requires_args: false,
    execution: CommandExecution::Immediate,
};

/// Built-in `/mode` command metadata.
pub const BUILTIN_MODE: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "mode",
    description: "Switch or inspect the active session mode",
    usage: Some("[auto|plan|manual|yolo]"),
    requires_args: false,
    execution: CommandExecution::Immediate,
};

/// Built-in `/model` command metadata.
pub const BUILTIN_MODEL: BuiltinCommandMeta = BuiltinCommandMeta {
    name: "model",
    description: "Switch or inspect the active model",
    usage: Some("[name]"),
    requires_args: false,
    execution: CommandExecution::Immediate,
};

const HEADLESS_BUILTINS: &[HeadlessBuiltin] = &[
    HeadlessBuiltin::Compact,
    HeadlessBuiltin::Context,
    HeadlessBuiltin::Doctor,
    HeadlessBuiltin::Effort,
    HeadlessBuiltin::Mode,
    HeadlessBuiltin::Model,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadlessBuiltin {
    Compact,
    Context,
    Doctor,
    Effort,
    Mode,
    Model,
}

impl HeadlessBuiltin {
    const fn meta(self) -> BuiltinCommandMeta {
        match self {
            Self::Compact => BUILTIN_COMPACT,
            Self::Context => BUILTIN_CONTEXT,
            Self::Doctor => BUILTIN_DOCTOR,
            Self::Effort => BUILTIN_EFFORT,
            Self::Mode => BUILTIN_MODE,
            Self::Model => BUILTIN_MODEL,
        }
    }
}

/// Parsed headless slash-command action for ACP and other non-TUI frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessCommandAction {
    Compact {
        focus: Option<String>,
    },
    Context,
    Doctor,
    Effort(Option<String>),
    Mode(Option<SessionMode>),
    Model(Option<String>),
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
    /// Returns the scheduling class for this command.
    ///
    /// Plugin commands return [`CommandExecution::Immediate`] so callers can invoke the plugin
    /// immediately and handle `Markdown` / `System` outputs inline while queueing `Prompt` outputs
    /// behind any active turn.
    #[must_use]
    pub const fn execution(&self) -> CommandExecution {
        match self {
            Self::Context
            | Self::Doctor
            | Self::Effort(_)
            | Self::Mode(_)
            | Self::Model(_)
            | Self::Plugin { .. } => CommandExecution::Immediate,
            Self::Compact { .. } | Self::Skill { .. } => CommandExecution::Queued,
        }
    }
}

/// Qualified and deduplicated plugin command ready for registration in any command catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedPluginCommand {
    pub qualified_name: String,
    pub target: PluginCommandTarget,
    pub description: String,
    pub usage: Option<String>,
    pub requires_args: bool,
}

/// Outcome of resolving an unqualified plugin command suffix (`<name>` after `:`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSuffixMatch<'a, T> {
    Unique(&'a T),
    None,
    Ambiguous(Vec<&'a str>),
}

/// Normalizes, qualifies, and deduplicates plugin commands across plugins, skipping entries
/// where `is_taken` reports an existing command or alias collision.
#[must_use]
pub fn collect_qualified_plugin_commands(
    plugin_commands: &[(String, Vec<PluginCommand>)],
    is_taken: impl Fn(&str) -> bool,
) -> Vec<QualifiedPluginCommand> {
    let mut qualified_all = Vec::new();
    let mut seen_global = HashSet::new();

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
            let Some(qualified) = qualify_plugin_command(plugin_name, &plugin_ns, &cmd.name) else {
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
            if is_taken(&qualified) || !seen_global.insert(qualified.clone()) {
                tracing::warn!(
                    plugin = %plugin_name,
                    command = %qualified,
                    "skipping duplicate qualified plugin command"
                );
                continue;
            }
            qualified_all.push(QualifiedPluginCommand {
                qualified_name: qualified,
                target: PluginCommandTarget {
                    plugin: plugin_name.clone(),
                    command: cmd.name.clone(),
                },
                description: cmd.description.clone(),
                usage: format_command_usage(&cmd.arguments),
                requires_args: cmd.arguments.iter().any(|arg| arg.required),
            });
        }
    }

    qualified_all
}

/// Resolves an unqualified `name` against plugin command suffixes (`<plugin>:<name>`).
pub fn resolve_plugin_suffix<'a, T>(
    name: &str,
    entries: impl IntoIterator<Item = (&'a CommandSpec, &'a T)>,
) -> PluginSuffixMatch<'a, T> {
    if name.is_empty() || name.contains(':') {
        return PluginSuffixMatch::None;
    }

    let matches: Vec<(&'a CommandSpec, &'a T)> = entries
        .into_iter()
        .filter(|(spec, _)| {
            matches!(spec.source, CommandSource::Plugin(_))
                && spec
                    .name
                    .split_once(':')
                    .is_some_and(|(_, suffix)| suffix == name)
        })
        .collect();

    match matches.as_slice() {
        [(_, single)] => PluginSuffixMatch::Unique(single),
        [] => PluginSuffixMatch::None,
        many => {
            PluginSuffixMatch::Ambiguous(many.iter().map(|(spec, _)| spec.name.as_str()).collect())
        }
    }
}

/// Formats an ambiguity diagnostic for a plugin command suffix with multiple matches.
#[must_use]
pub fn format_ambiguous_command_error(prefix: char, name: &str, matches: &[&str]) -> String {
    let list = matches
        .iter()
        .map(|qualified| format!("{prefix}{qualified}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("Ambiguous command `{prefix}{name}`, matches: {list}.")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogEntryKind {
    BuiltIn(HeadlessBuiltin),
    Skill { name: String },
    Plugin(PluginCommandTarget),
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

        for &builtin in HEADLESS_BUILTINS {
            if builtin == HeadlessBuiltin::Doctor && !has_doctor {
                continue;
            }
            let meta = builtin.meta();
            catalog.entries.insert(
                meta.name.to_owned(),
                CatalogEntry {
                    spec: meta.to_spec(),
                    kind: CatalogEntryKind::BuiltIn(builtin),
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
                            requires_args: false,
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

        let qualified = collect_qualified_plugin_commands(plugin_commands, |name| {
            catalog.entries.contains_key(name)
        });
        for cmd in qualified {
            catalog.entries.insert(
                cmd.qualified_name.clone(),
                CatalogEntry {
                    spec: CommandSpec {
                        name: cmd.qualified_name,
                        description: cmd.description,
                        usage: cmd.usage,
                        requires_args: cmd.requires_args,
                        source: CommandSource::Plugin(cmd.target.clone()),
                        execution: CommandExecution::Immediate,
                    },
                    kind: CatalogEntryKind::Plugin(cmd.target),
                },
            );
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

        match resolve_plugin_suffix(name, self.entries.values().map(|e| (&e.spec, e))) {
            PluginSuffixMatch::Unique(entry) => Ok(Some(entry)),
            PluginSuffixMatch::None => Ok(None),
            PluginSuffixMatch::Ambiguous(matches) => {
                Err(format_ambiguous_command_error('/', name, &matches))
            }
        }
    }
}

/// Parses `input` against `catalog`, matching cataloged built-ins, skills, and plugin commands.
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
        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Compact) => Ok(HeadlessCommandAction::Compact {
            focus: (!args.is_empty()).then(|| args.to_owned()),
        }),

        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Context) => {
            if args.is_empty() {
                Ok(HeadlessCommandAction::Context)
            } else {
                Err(BUILTIN_CONTEXT.usage_error())
            }
        }

        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Doctor) => {
            if args.is_empty() {
                Ok(HeadlessCommandAction::Doctor)
            } else {
                Err(BUILTIN_DOCTOR.usage_error())
            }
        }

        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Effort) => Ok(HeadlessCommandAction::Effort(
            (!args.is_empty()).then(|| args.to_owned()),
        )),

        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Mode) => {
            if args.is_empty() {
                Ok(HeadlessCommandAction::Mode(None))
            } else {
                SessionMode::from_str(args).map(|mode| HeadlessCommandAction::Mode(Some(mode)))
            }
        }

        CatalogEntryKind::BuiltIn(HeadlessBuiltin::Model) => Ok(HeadlessCommandAction::Model(
            (!args.is_empty()).then(|| args.to_owned()),
        )),

        CatalogEntryKind::Skill { name } => Ok(HeadlessCommandAction::Skill {
            name: name.clone(),
            args: args.to_owned(),
        }),

        CatalogEntryKind::Plugin(target) => Ok(HeadlessCommandAction::Plugin {
            plugin_name: target.plugin.clone(),
            command_name: target.command.clone(),
            args: args.to_owned(),
        }),
    })
}

/// Queries live commands from plugins in `plugins` that declare static commands or negotiate
/// `dynamic_commands`, falling back to manifest declarations when `command/list` fails.
pub async fn collect_plugin_commands(plugins: &PluginManager) -> Vec<(String, Vec<PluginCommand>)> {
    collect_plugin_commands_from_clients(plugins.plugins()).await
}

/// Queries live commands from `plugins` that declare static commands or negotiate
/// `dynamic_commands`, falling back to manifest declarations when `command/list` fails.
pub async fn collect_plugin_commands_from_clients(
    plugins: &[Arc<PluginClient>],
) -> Vec<(String, Vec<PluginCommand>)> {
    let mut collected = Vec::with_capacity(plugins.len());
    for client in plugins {
        let manifest = client.manifest();
        if manifest.commands.is_empty()
            && !client.negotiated_protocol().capabilities.dynamic_commands
        {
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

/// Collects static manifest-declared commands from `plugins` without performing RPC.
#[must_use]
pub fn collect_manifest_plugin_commands(
    plugins: &[Arc<PluginClient>],
) -> Vec<(String, Vec<PluginCommand>)> {
    plugins
        .iter()
        .map(|client| {
            let manifest = client.manifest();
            (manifest.name.clone(), manifest.commands.clone())
        })
        .collect()
}

fn normalize_plugin_namespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join("-")
}

fn qualify_plugin_command(plugin_name: &str, plugin_ns: &str, raw_cmd: &str) -> Option<String> {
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

fn normalize_command_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn format_command_usage(arguments: &[PluginCommandArg]) -> Option<String> {
    (!arguments.is_empty()).then(|| {
        arguments
            .iter()
            .map(|arg| {
                let arg_name = &arg.name;
                if arg.required {
                    format!("<{arg_name}>")
                } else {
                    format!("[{arg_name}]")
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        CommandExecution, CommandSource, HeadlessCommandAction, HeadlessCommandCatalog,
        PluginCommandTarget, collect_manifest_plugin_commands, collect_plugin_commands,
        collect_qualified_plugin_commands, parse_headless_command,
    };
    use crate::permissions::SessionMode;
    use crate::plugin::{
        PluginCapabilities, PluginCommand, PluginCommandArg, PluginManager, PluginManifest,
        RpcError,
    };
    use crate::skills::{SKILL_FILENAME, SkillRegistry};
    use crate::test_support::{ScriptedPlugin, ScriptedReply, test_manifest};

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
        let expected_target = PluginCommandTarget {
            plugin: "stats".into(),
            command: "summary".into(),
        };
        assert_eq!(plugin_spec.usage.as_deref(), Some("[range]"));
        assert!(!plugin_spec.requires_args);
        assert_eq!(plugin_spec.source, CommandSource::Plugin(expected_target));
        assert_eq!(plugin_spec.execution, CommandExecution::Immediate);
    }

    #[test]
    fn catalog_and_qualification_preserve_requires_args_when_optional_precedes_required() {
        let plugins = vec![(
            "deploy".to_owned(),
            vec![
                plugin_cmd(
                    "release",
                    "Deploy with optional flag and required target",
                    vec![
                        PluginCommandArg {
                            name: "flag".to_owned(),
                            description: None,
                            required: false,
                        },
                        PluginCommandArg {
                            name: "target".to_owned(),
                            description: None,
                            required: true,
                        },
                    ],
                ),
                plugin_cmd(
                    "status",
                    "Show status with optional filter",
                    vec![PluginCommandArg {
                        name: "flag".to_owned(),
                        description: None,
                        required: false,
                    }],
                ),
            ],
        )];

        let catalog = HeadlessCommandCatalog::build(false, None, &plugins);
        let release = catalog
            .specs()
            .into_iter()
            .find(|spec| spec.name == "deploy:release")
            .expect("deploy:release spec");
        assert_eq!(release.usage.as_deref(), Some("[flag] <target>"));
        assert!(release.requires_args);
        assert_eq!(
            release.plugin_target(),
            Some(&PluginCommandTarget {
                plugin: "deploy".into(),
                command: "release".into(),
            })
        );

        let status = catalog
            .specs()
            .into_iter()
            .find(|spec| spec.name == "deploy:status")
            .expect("deploy:status spec");
        assert_eq!(status.usage.as_deref(), Some("[flag]"));
        assert!(!status.requires_args);

        let context = catalog
            .specs()
            .into_iter()
            .find(|spec| spec.name == "context")
            .expect("context spec");
        assert!(!context.requires_args);
        assert_eq!(context.plugin_target(), None);
    }

    #[test]
    fn parse_headless_command_handles_builtins_and_uncataloged_paths() {
        let catalog = HeadlessCommandCatalog::build(true, None, &[]);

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
        assert_eq!(
            parse_headless_command(&catalog, "/mode"),
            Some(Ok(HeadlessCommandAction::Mode(None)))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/mode plan"),
            Some(Ok(HeadlessCommandAction::Mode(Some(SessionMode::Plan))))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/model fast"),
            Some(Ok(HeadlessCommandAction::Model(Some("fast".into()))))
        );
        assert_eq!(
            parse_headless_command(&catalog, "/effort high"),
            Some(Ok(HeadlessCommandAction::Effort(Some("high".into()))))
        );

        assert_eq!(parse_headless_command(&catalog, "hello world"), None);
        assert_eq!(parse_headless_command(&catalog, "/Users/foo/bar"), None);
        assert_eq!(parse_headless_command(&catalog, "/tmp/test.txt"), None);
        assert_eq!(parse_headless_command(&catalog, "/unknown arg"), None);
        assert_eq!(parse_headless_command(&catalog, "/"), None);
        assert!(matches!(
            parse_headless_command(&catalog, "/context extra"),
            Some(Err(msg)) if msg.contains("usage: /context")
        ));
        assert!(matches!(
            parse_headless_command(&catalog, "/doctor extra"),
            Some(Err(msg)) if msg.contains("usage: /doctor")
        ));
        assert!(matches!(
            parse_headless_command(&catalog, "/mode bogus"),
            Some(Err(_))
        ));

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

    #[test]
    fn collect_qualified_plugin_commands_normalizes_deduplicates_and_filters() {
        let cases = [
            (
                "normalizes namespace, leading slash, whitespace, and usage",
                vec![(
                    "my plugin".to_owned(),
                    vec![plugin_cmd(
                        " /run check ",
                        "Run check",
                        vec![
                            PluginCommandArg {
                                name: "target".to_owned(),
                                description: None,
                                required: true,
                            },
                            PluginCommandArg {
                                name: "extra".to_owned(),
                                description: None,
                                required: false,
                            },
                        ],
                    )],
                )],
                vec!["taken:cmd"],
                vec![(
                    "my-plugin:run-check",
                    "my plugin",
                    " /run check ",
                    Some("<target> [extra]"),
                    true,
                )],
            ),
            (
                "preserves pre-qualified commands and skips invalid or empty names",
                vec![
                    (
                        "   ".to_owned(),
                        vec![plugin_cmd("ignored", "Ignored", vec![])],
                    ),
                    (
                        "tools".to_owned(),
                        vec![
                            plugin_cmd("", "Empty", vec![]),
                            plugin_cmd("/", "Slash only", vec![]),
                            plugin_cmd(":broken", "Missing ns", vec![]),
                            plugin_cmd("ns:", "Missing name", vec![]),
                            plugin_cmd("custom:run", "Pre-qualified", vec![]),
                            plugin_cmd("custom:run", "Duplicate in plugin", vec![]),
                        ],
                    ),
                ],
                vec![],
                vec![("custom:run", "tools", "custom:run", None, false)],
            ),
            (
                "skips cross-plugin duplicates and taken collisions",
                vec![
                    (
                        "alpha".to_owned(),
                        vec![
                            plugin_cmd("taken:cmd", "Collides with taken", vec![]),
                            plugin_cmd("shared:op", "First wins", vec![]),
                        ],
                    ),
                    (
                        "beta".to_owned(),
                        vec![plugin_cmd("shared:op", "Second dropped", vec![])],
                    ),
                ],
                vec!["taken:cmd"],
                vec![("shared:op", "alpha", "shared:op", None, false)],
            ),
        ];

        for (label, input, taken, expected) in cases {
            let collected = collect_qualified_plugin_commands(&input, |name| taken.contains(&name));
            let actual: Vec<(&str, &str, &str, Option<&str>, bool)> = collected
                .iter()
                .map(|c| {
                    (
                        c.qualified_name.as_str(),
                        c.target.plugin.as_str(),
                        c.target.command.as_str(),
                        c.usage.as_deref(),
                        c.requires_args,
                    )
                })
                .collect();
            assert_eq!(actual, expected, "case `{label}`");
        }
    }

    #[tokio::test]
    async fn collect_plugin_commands_queries_dynamic_and_falls_back_to_manifest() {
        let silent = Arc::new(
            ScriptedPlugin::new(test_manifest("silent"))
                .connect()
                .await
                .expect("connect silent"),
        );

        let dynamic_manifest = PluginManifest {
            capabilities: PluginCapabilities {
                dynamic_commands: true,
                ..PluginCapabilities::default()
            },
            ..test_manifest("dynamic")
        };
        let dynamic = Arc::new(
            ScriptedPlugin::new(dynamic_manifest)
                .on_request("command/list", |_| {
                    ScriptedReply::Result(json!({
                        "commands": [{ "name": "live", "description": "Live dynamic command" }]
                    }))
                })
                .connect()
                .await
                .expect("connect dynamic"),
        );

        let fallback_manifest = PluginManifest {
            commands: vec![plugin_cmd("static", "Static fallback", vec![])],
            ..test_manifest("fallback")
        };
        let fallback = Arc::new(
            ScriptedPlugin::new(fallback_manifest)
                .on_request("command/list", |_| {
                    ScriptedReply::Error(RpcError::method_not_found("command/list"))
                })
                .connect()
                .await
                .expect("connect fallback"),
        );

        let manager = PluginManager::from_clients(vec![silent, dynamic, fallback]);
        let collected = collect_plugin_commands(&manager).await;

        let summary: Vec<(&str, Vec<&str>)> = collected
            .iter()
            .map(|(plugin, cmds)| {
                (
                    plugin.as_str(),
                    cmds.iter().map(|c| c.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![("dynamic", vec!["live"]), ("fallback", vec!["static"])]
        );

        let manifest_only = collect_manifest_plugin_commands(manager.plugins());
        let manifest_summary: Vec<(&str, Vec<&str>)> = manifest_only
            .iter()
            .map(|(plugin, cmds)| {
                (
                    plugin.as_str(),
                    cmds.iter().map(|c| c.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            manifest_summary,
            vec![
                ("silent", vec![]),
                ("dynamic", vec![]),
                ("fallback", vec!["static"]),
            ]
        );
    }

    fn plugin_cmd(name: &str, description: &str, args: Vec<PluginCommandArg>) -> PluginCommand {
        PluginCommand {
            name: name.to_owned(),
            description: description.to_owned(),
            default_keybinding: None,
            arguments: args,
        }
    }
}
