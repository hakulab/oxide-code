//! Pluggable slash command registry shared by built-in and extension commands.

mod builtins;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::plugin::PluginClient;
use ox_core::skills::SkillRegistry;

use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
use crate::render::markdown::CodeBlockSnippet;

/// Core built-in commands that plugins and skills cannot shadow.
const PROTECTED_BUILTINS: &[&str] = &[
    "btw",
    "clear",
    "clear-screen",
    "compact",
    "context",
    "copy",
    "export",
    "fork",
    "help",
    "palette",
    "peers",
    "permissions",
    "plugin",
    "quit",
    "resume",
    "rewind",
    "side",
];

/// Origin of a registered slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    /// Core built-in command shipped with `ox-tui`.
    BuiltIn,
    /// User-invocable skill discovered from the workspace or user config.
    Skill,
    /// Slash command advertised by an active plugin (carries the plugin name).
    Plugin(String),
}

/// Metadata describing a registered slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    /// Short one-line description shown in `/help`.
    pub description: String,
    /// Optional argument usage hint shown in `/help`.
    pub usage: Option<String>,
    /// Origin of this command.
    pub source: CommandSource,
}

/// Read-only application context passed to slash command handlers during dispatch.
pub struct CommandContext<'a> {
    /// Current conversation transcript entries.
    pub entries: &'a [TranscriptEntry],
    /// Active model identifier or display name.
    pub model: &'a str,
    /// Active session identifier, if any.
    pub session_id: Option<&'a str>,
    /// Active working directory, if any.
    pub cwd: Option<&'a Path>,
    /// Active keymap (used by `/help`).
    pub keymap: &'a Keymap,
    /// Command registry itself (used by `/help`).
    pub registry: &'a CommandRegistry,
    /// Current Unix timestamp in seconds (used for default export filenames).
    pub now_secs: u64,
}

/// Subcommand parsed from `/side [topic | list | close]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideChatCmd {
    /// Open or focus the side-chat pane, optionally forking a new titled branch.
    Open(Option<String>),
    /// List direct child side-chat branches of the active session.
    List,
    /// Cancel any active side stream and close the side-chat pane.
    Close,
}

/// Subcommand parsed from `/permissions [list | clear [session|project|all]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionsCmd {
    /// List persisted tool permission allowlist rules.
    List,
    /// Clear allowlist rules for the current session.
    ClearSession,
    /// Clear allowlist rules for the current project.
    ClearProject,
    /// Clear all persisted allowlist rules.
    ClearAll,
}

/// Subcommand parsed from `/plugin <reload>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCmd {
    /// Restart and reload all configured plugins.
    Reload,
}

/// Effect returned by executing a slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEffect {
    /// Exit the TUI cleanly.
    Quit,
    /// Clear the transcript and conversation history.
    ClearTranscript,
    /// Redraw the screen and hide earlier turns, keeping an optional number of recent turns.
    ClearScreen(Option<usize>),
    /// Open the searchable command palette overlay.
    OpenPalette,
    /// List active in-process peers and other live `ox` sessions (`/peers`).
    ListPeers,
    /// Open the fullscreen searchable session picker, or switch directly to `Some(session_id)`.
    OpenResume(Option<String>),
    /// Open the interactive rewind picker overlay.
    OpenRewind {
        /// Whether to prefill the input composer with the rewound turn's prompt.
        prefill: bool,
    },
    /// Append a system message to the transcript.
    SystemMessage(String),
    /// Append a rendered Markdown message to the transcript.
    MarkdownMessage(String),
    /// Open an inline [`Overlay`] primitive.
    OpenOverlay(Overlay),
    /// Submit a prompt to the agent (for example, from a user-invocable skill slash command).
    SubmitPrompt(String),
    /// Ask an ephemeral read-only side question without modifying conversation history.
    AskSideQuestion(String),
    /// Fork the active session, optionally up to a zero-based user turn index.
    Fork(Option<usize>),
    /// Manage side-chat session branches (`/side [topic | list | close]`).
    SideChat(SideChatCmd),
    /// Inspect or clear persisted tool permission allowlist rules.
    Permissions(PermissionsCmd),
    /// Manage active plugins (`/plugin reload`).
    Plugin(PluginCmd),
    /// Compact conversation history, with an optional focus instruction.
    Compact(Option<String>),
    /// Open the read-only context window token breakdown overlay (`/context`).
    OpenContext,
    /// Copy text to the system clipboard via OSC 52.
    CopyToClipboard(String),
    /// Open the interactive code-block picker overlay for the given extracted snippets.
    OpenCodeBlockPicker(Vec<CodeBlockSnippet>),
    /// Write UTF-8 text content to a file on disk.
    WriteFile {
        /// Destination file path.
        path: PathBuf,
        /// UTF-8 file content to write.
        content: String,
    },
    /// Invoke a plugin-provided slash command asynchronously via `command/invoke`.
    InvokePluginCommand {
        /// Name of the plugin owning the command.
        plugin: String,
        /// Command name without the leading `/`.
        command: String,
        /// Raw argument string passed after the command name.
        args: String,
    },
}

type CommandHandler = Arc<dyn Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync>;

#[derive(Clone)]
struct RegisteredCommand {
    spec: CommandSpec,
    handler: CommandHandler,
}

impl fmt::Debug for RegisteredCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredCommand")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

/// Summary returned by [`CommandRegistry::register_plugin_commands`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginCommandRegistration {
    /// Number of newly registered canonical plugin commands.
    pub registered: usize,
    /// Warnings emitted for invalid command names or collisions.
    pub warnings: Vec<String>,
}

/// Registry of slash commands (`/help`, `/clear`, `/quit`, and future plugin commands).
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, RegisteredCommand>,
    aliases: BTreeMap<String, String>,
    contested_plugin_aliases: BTreeMap<String, Vec<(String, String)>>,
}

#[derive(Debug, Clone)]
struct BareClaim {
    plugin: String,
    qualified: String,
    registered: bool,
}

impl CommandRegistry {
    /// Creates a registry pre-populated with built-in slash commands and aliases.
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        builtins::register_builtins(&mut registry);
        registry
    }

    /// Registers or replaces a stateless slash command with [`CommandSource::BuiltIn`].
    pub fn register<F>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) where
        F: Fn(&str) -> CommandEffect + Send + Sync + 'static,
    {
        let spec = CommandSpec {
            name: name.into(),
            description: description.into(),
            usage: None,
            source: CommandSource::BuiltIn,
        };
        self.register_with_context(spec, move |args, _| handler(args));
    }

    /// Registers or replaces a context-aware slash command with full [`CommandSpec`] metadata.
    pub fn register_with_context<F>(&mut self, spec: CommandSpec, handler: F)
    where
        F: Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync + 'static,
    {
        let name = spec.name.clone();
        self.commands.insert(
            name,
            RegisteredCommand {
                spec,
                handler: Arc::new(handler),
            },
        );
    }

    /// Registers or replaces an alias pointing to a canonical command name.
    pub fn register_alias(&mut self, alias: impl Into<String>, target: impl Into<String>) {
        self.aliases.insert(alias.into(), target.into());
    }

    /// Registers slash commands advertised by active plugins under `/<plugin>:<name>`.
    ///
    /// Uncontested bare `/<name>` aliases are registered when they do not collide with built-in
    /// commands, built-in aliases, or another plugin's command (overriding any skill of the same
    /// name). Collisions and invalid names are recorded in the returned
    /// [`PluginCommandRegistration::warnings`].
    pub fn register_plugin_commands(
        &mut self,
        plugins: &[Arc<PluginClient>],
    ) -> PluginCommandRegistration {
        let mut warnings = Vec::new();
        let mut bare_claims: BTreeMap<String, Vec<BareClaim>> = BTreeMap::new();
        let registered =
            self.register_qualified_plugin_commands(plugins, &mut bare_claims, &mut warnings);
        self.register_plugin_bare_aliases(bare_claims, &mut warnings);

        PluginCommandRegistration {
            registered,
            warnings,
        }
    }

    /// Removes all registered plugin commands, their bare aliases, and contested-alias records.
    pub fn clear_plugin_commands(&mut self) {
        self.aliases.retain(|_, target| {
            !self
                .commands
                .get(target)
                .is_some_and(|cmd| matches!(cmd.spec.source, CommandSource::Plugin(_)))
        });
        self.commands
            .retain(|_, cmd| !matches!(cmd.spec.source, CommandSource::Plugin(_)));
        self.contested_plugin_aliases.clear();
    }

    fn register_qualified_plugin_commands(
        &mut self,
        plugins: &[Arc<PluginClient>],
        bare_claims: &mut BTreeMap<String, Vec<BareClaim>>,
        warnings: &mut Vec<String>,
    ) -> usize {
        let mut registered = 0;

        for client in plugins {
            let manifest = client.manifest();
            if manifest.commands.is_empty() {
                continue;
            }
            let plugin_name = manifest.name.clone();
            let plugin_ns = normalize_plugin_namespace(&plugin_name);
            if plugin_ns.is_empty() {
                tracing::warn!(
                    plugin = %plugin_name,
                    "skipping plugin commands with empty namespace"
                );
                warnings.push(format!(
                    "Plugin `{plugin_name}` has an empty namespace; skipping its slash commands."
                ));
                continue;
            }

            let mut seen_in_plugin = HashSet::new();
            for cmd in &manifest.commands {
                let Some((qualified, bare_candidate)) =
                    qualify_plugin_command(&plugin_name, &plugin_ns, &cmd.name, warnings)
                else {
                    continue;
                };

                if !seen_in_plugin.insert(qualified.clone()) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate command declaration in plugin manifest"
                    );
                    warnings.push(format!(
                        "Plugin `{plugin_name}` declared duplicate command `/{qualified}`; keeping first declaration."
                    ));
                    continue;
                }

                if self.commands.contains_key(&qualified) || self.aliases.contains_key(&qualified) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate qualified plugin command"
                    );
                    warnings.push(format!(
                        "Plugin `{plugin_name}` command `/{qualified}` collides with an existing command; keeping first registration."
                    ));
                    if let Some(bare) = bare_candidate {
                        bare_claims.entry(bare).or_default().push(BareClaim {
                            plugin: plugin_name.clone(),
                            qualified,
                            registered: false,
                        });
                    }
                    continue;
                }

                let usage = format_command_usage(&cmd.arguments);
                let plugin = plugin_name.clone();
                let command = cmd.name.clone();
                self.register_with_context(
                    CommandSpec {
                        name: qualified.clone(),
                        description: cmd.description.clone(),
                        usage,
                        source: CommandSource::Plugin(plugin_name.clone()),
                    },
                    move |args, _| CommandEffect::InvokePluginCommand {
                        plugin: plugin.clone(),
                        command: command.clone(),
                        args: args.to_owned(),
                    },
                );
                registered += 1;

                if let Some(bare) = bare_candidate {
                    bare_claims.entry(bare).or_default().push(BareClaim {
                        plugin: plugin_name.clone(),
                        qualified,
                        registered: true,
                    });
                }
            }
        }

        registered
    }

    fn register_plugin_bare_aliases(
        &mut self,
        bare_claims: BTreeMap<String, Vec<BareClaim>>,
        warnings: &mut Vec<String>,
    ) {
        for (bare, claimants) in bare_claims {
            let collides_with_builtin = PROTECTED_BUILTINS.contains(&bare.as_str())
                || self
                    .commands
                    .get(&bare)
                    .is_some_and(|existing| matches!(existing.spec.source, CommandSource::BuiltIn));
            if collides_with_builtin {
                warn_builtin_collision(&bare, "command", &claimants, warnings);
                continue;
            }

            let mut all_claimants: Vec<BareClaim> = Vec::new();
            if let Some(prior) = self.contested_plugin_aliases.get(&bare) {
                for (plugin, qualified) in prior {
                    all_claimants.push(BareClaim {
                        plugin: plugin.clone(),
                        qualified: qualified.clone(),
                        registered: true,
                    });
                }
            }

            if let Some(target) = self.aliases.get(&bare).cloned() {
                let existing_plugin =
                    self.commands
                        .get(&target)
                        .and_then(|cmd| match &cmd.spec.source {
                            CommandSource::Plugin(plugin) => Some(plugin.clone()),
                            CommandSource::BuiltIn | CommandSource::Skill => None,
                        });
                if let Some(existing_plugin) = existing_plugin {
                    self.aliases.remove(&bare);
                    all_claimants.push(BareClaim {
                        plugin: existing_plugin,
                        qualified: target,
                        registered: true,
                    });
                } else {
                    warn_builtin_collision(&bare, "alias", &claimants, warnings);
                    continue;
                }
            }

            for claim in claimants {
                if !all_claimants
                    .iter()
                    .any(|c| c.plugin == claim.plugin && c.qualified == claim.qualified)
                {
                    all_claimants.push(claim);
                }
            }

            if all_claimants.len() > 1 {
                self.contested_plugin_aliases.insert(
                    bare.clone(),
                    all_claimants
                        .iter()
                        .map(|c| (c.plugin.clone(), c.qualified.clone()))
                        .collect(),
                );
                let (plugins_csv, qualified_csv) = format_collision_lists(&all_claimants);
                tracing::warn!(
                    command = %bare,
                    plugins = %plugins_csv,
                    "plugin command collision; bare alias disabled"
                );
                warnings.push(format!(
                    "Plugin command collision on `/{bare}` between {plugins_csv}; bare `/{bare}` disabled (use {qualified_csv})."
                ));
                continue;
            }

            if let Some(claim) = all_claimants.into_iter().next()
                && claim.registered
            {
                if self
                    .commands
                    .get(&bare)
                    .is_some_and(|existing| matches!(existing.spec.source, CommandSource::Skill))
                {
                    self.commands.remove(&bare);
                }
                self.register_alias(bare, claim.qualified);
            }
        }
    }

    /// Registers all `user_invocable` skills from `skills` as `/<name>` slash commands.
    ///
    /// Skills whose name collides with an already-registered command or alias are skipped so
    /// built-in and plugin commands cannot be shadowed. Returns the number of newly registered
    /// skill commands.
    pub fn register_skills(&mut self, skills: &Arc<SkillRegistry>) -> usize {
        let mut registered = 0;
        for skill in skills.user_invocable() {
            if self.commands.contains_key(&skill.name) || self.aliases.contains_key(&skill.name) {
                continue;
            }

            let skill_name = skill.name.clone();
            let registry = Arc::clone(skills);
            self.register_with_context(
                CommandSpec {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    usage: None,
                    source: CommandSource::Skill,
                },
                move |args, _| match registry.load_body(&skill_name) {
                    Ok(body) => CommandEffect::SubmitPrompt(ox_core::skills::format_skill_prompt(
                        &skill_name,
                        &body,
                        args,
                    )),

                    Err(err) => CommandEffect::SystemMessage(format!(
                        "failed to load skill `{skill_name}`: {err}"
                    )),
                },
            );
            registered += 1;
        }
        registered
    }

    /// Returns all aliases targeting `target` in alphabetical order.
    pub fn aliases_for(&self, target: &str) -> Vec<&str> {
        self.aliases
            .iter()
            .filter_map(|(alias, canonical)| (canonical == target).then_some(alias.as_str()))
            .collect()
    }

    /// Returns all aliases targeting plugin commands paired with their canonical [`CommandSpec`],
    /// in alphabetical order by alias name.
    pub fn plugin_aliases(&self) -> Vec<(&str, &CommandSpec)> {
        self.aliases
            .iter()
            .filter_map(|(alias, target)| {
                let spec = &self.commands.get(target)?.spec;
                matches!(spec.source, CommandSource::Plugin(_)).then_some((alias.as_str(), spec))
            })
            .collect()
    }

    /// Returns all registered command specifications in alphabetical order.
    pub fn specs(&self) -> Vec<&CommandSpec> {
        self.commands.values().map(|cmd| &cmd.spec).collect()
    }

    /// Dispatches a command input if `input` starts with `prefix`.
    ///
    /// Returns `None` for regular prompts that do not start with `prefix`.
    pub fn dispatch(
        &self,
        input: &str,
        prefix: char,
        ctx: &CommandContext<'_>,
    ) -> Option<CommandEffect> {
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix(prefix)?;
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(cmd, tail)| (cmd, tail.trim()));

        if let Some(effect) = self.dispatch_by_name(name, args, ctx) {
            Some(effect)
        } else {
            Some(CommandEffect::SystemMessage(format!(
                "unknown command: {prefix}{name} (try {prefix}help)"
            )))
        }
    }

    /// Dispatches a registered command by canonical name or alias without parsing a prefix.
    pub fn dispatch_by_name(
        &self,
        name: &str,
        args: &str,
        ctx: &CommandContext<'_>,
    ) -> Option<CommandEffect> {
        let canonical = self.aliases.get(name).map_or(name, String::as_str);
        self.commands
            .get(canonical)
            .map(|cmd| (cmd.handler)(args, ctx))
    }

    /// Dispatches a slash command with an empty default [`CommandContext`].
    #[cfg(test)]
    fn dispatch_stateless(&self, input: &str) -> Option<CommandEffect> {
        let keymap = Keymap::default();
        let ctx = CommandContext {
            entries: &[],
            model: "",
            session_id: None,
            cwd: None,
            keymap: &keymap,
            registry: self,
            now_secs: 0,
        };
        self.dispatch(input, '/', &ctx)
    }

    /// Formats the registered slash commands and active [`Keymap`] as Markdown tables.
    #[must_use]
    pub fn format_help_markdown(&self, keymap: &Keymap) -> String {
        let mut lines = vec![
            "## Slash Commands".to_owned(),
            String::new(),
            "| Command | Description |".to_owned(),
            "| --- | --- |".to_owned(),
        ];

        for cmd in self.commands.values() {
            let aliases = self.aliases_for(&cmd.spec.name);
            let label = if aliases.is_empty() {
                format!("`/{}`", cmd.spec.name)
            } else {
                let formatted = aliases
                    .into_iter()
                    .map(|alias| format!("`/{alias}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("`/{}` ({formatted})", cmd.spec.name)
            };
            lines.push(format!("| {label} | {} |", cmd.spec.description));
        }

        lines.push(String::new());
        lines.push("## Keybindings".to_owned());
        lines.push(String::new());
        lines.push("| Action | Keys | Description |".to_owned());
        lines.push("| --- | --- | --- |".to_owned());

        for &action in CommandId::ALL {
            let sequences = keymap.sequences_for(action);
            let keys = if sequences.is_empty() {
                "*(unbound)*".to_owned()
            } else {
                sequences
                    .into_iter()
                    .map(|seq| format!("`{seq}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            lines.push(format!(
                "| `{}` | {keys} | {} |",
                action.name(),
                action.description()
            ));
        }

        lines.join("\n")
    }
}

fn normalize_plugin_namespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join("-")
}

fn qualify_plugin_command(
    plugin_name: &str,
    plugin_ns: &str,
    raw_cmd: &str,
    warnings: &mut Vec<String>,
) -> Option<(String, Option<String>)> {
    let norm_cmd = normalize_command_name(raw_cmd);
    if norm_cmd.is_empty() {
        tracing::warn!(
            plugin = %plugin_name,
            command = %raw_cmd,
            "skipping plugin command with empty name"
        );
        warnings.push(format!(
            "Plugin `{plugin_name}` declared a command with an empty name; skipping."
        ));
        return None;
    }

    if let Some((ns, name)) = norm_cmd.split_once(':') {
        if ns.is_empty() || name.is_empty() {
            tracing::warn!(
                plugin = %plugin_name,
                command = %raw_cmd,
                "skipping plugin command with invalid qualified name"
            );
            warnings.push(format!(
                "Plugin `{plugin_name}` declared a command with an invalid qualified name `{norm_cmd}`; skipping."
            ));
            return None;
        }
        Some((norm_cmd, None))
    } else {
        Some((format!("{plugin_ns}:{norm_cmd}"), Some(norm_cmd)))
    }
}

fn normalize_command_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn format_command_usage(arguments: &[ox_core::plugin::PluginCommandArg]) -> Option<String> {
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

fn warn_builtin_collision(
    bare: &str,
    kind: &str,
    claimants: &[BareClaim],
    warnings: &mut Vec<String>,
) {
    for claim in claimants {
        tracing::warn!(
            plugin = %claim.plugin,
            command = %bare,
            qualified = %claim.qualified,
            kind,
            "plugin command collides with built-in"
        );
        warnings.push(format!(
            "Plugin `{}` command `/{bare}` collides with built-in {kind} `/{bare}`; use `/{}` instead.",
            claim.plugin, claim.qualified
        ));
    }
}

fn format_collision_lists(claimants: &[BareClaim]) -> (String, String) {
    let mut seen_plugins = HashSet::new();
    let plugins_csv = claimants
        .iter()
        .filter(|claim| seen_plugins.insert(claim.plugin.as_str()))
        .map(|claim| format!("`{}`", claim.plugin))
        .collect::<Vec<_>>()
        .join(", ");

    let mut seen_qualified = HashSet::new();
    let qualified_csv = claimants
        .iter()
        .filter(|claim| seen_qualified.insert(claim.qualified.as_str()))
        .map(|claim| format!("`/{}`", claim.qualified))
        .collect::<Vec<_>>()
        .join(", ");

    (plugins_csv, qualified_csv)
}

#[cfg(test)]
mod tests;
