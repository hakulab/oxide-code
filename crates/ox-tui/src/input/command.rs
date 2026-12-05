//! Pluggable slash command registry shared by built-in and extension commands.

mod builtins;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::plugin::PluginClient;
use ox_core::skills::SkillRegistry;

pub(crate) use self::builtins::format_skill_block;
pub use self::builtins::format_usage_summary_markdown;
use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
use crate::render::markdown::CodeBlockSnippet;

/// Core built-in commands that plugins and skills cannot shadow.
const PROTECTED_BUILTINS: &[&str] = &[
    "clear",
    "clear-screen",
    "compact",
    "copy",
    "export",
    "fork",
    "help",
    "palette",
    "quit",
    "resume",
    "rewind",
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

/// Time window for `/stats` usage queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsRange {
    /// Past 24 hours.
    Day,
    /// Past 7 days.
    Week,
    /// Past 30 days.
    Month,
    /// All recorded history.
    All,
}

impl StatsRange {
    /// Returns a human-readable heading label for this range.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Day => "Last 24 hours",
            Self::Week => "Last 7 days",
            Self::Month => "Last 30 days",
            Self::All => "All time",
        }
    }

    /// Returns the inclusive lower bound timestamp in Unix epoch milliseconds relative to `now_ms`.
    pub const fn since_ms(self, now_ms: i64) -> Option<i64> {
        const MS_PER_DAY: i64 = 24 * 60 * 60 * 1000;
        match self {
            Self::Day => Some(now_ms.saturating_sub(MS_PER_DAY)),
            Self::Week => Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            Self::Month => Some(now_ms.saturating_sub(30 * MS_PER_DAY)),
            Self::All => None,
        }
    }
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
    /// Query and display usage statistics for the selected time window.
    ShowStats(StatsRange),
    /// Open the searchable command palette overlay.
    OpenPalette,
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
    /// Fork the active session, optionally up to a zero-based user turn index.
    Fork(Option<usize>),
    /// Compact conversation history, with an optional focus instruction.
    Compact(Option<String>),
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

/// Registry of slash commands (`/help`, `/clear`, `/quit`, and future plugin commands).
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, RegisteredCommand>,
    aliases: BTreeMap<String, String>,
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

    /// Registers slash commands advertised by active plugins.
    ///
    /// Protected core built-ins and aliases cannot be shadowed. Non-protected built-ins such as
    /// `/stats` and skill commands can be overridden by a plugin, and the first plugin advertising
    /// a given command name wins. Returns the number of newly registered plugin commands.
    pub fn register_plugin_commands(&mut self, plugins: &[Arc<PluginClient>]) -> usize {
        let mut registered = 0;
        for client in plugins {
            let manifest = client.manifest();
            let plugin_name = manifest.name.clone();
            for cmd in &manifest.commands {
                if PROTECTED_BUILTINS.contains(&cmd.name.as_str())
                    || self.aliases.contains_key(&cmd.name)
                {
                    continue;
                }
                if self.commands.get(&cmd.name).is_some_and(|existing| {
                    matches!(existing.spec.source, CommandSource::Plugin(_))
                }) {
                    continue;
                }

                let usage = (!cmd.arguments.is_empty()).then(|| {
                    cmd.arguments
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
                });

                let plugin = plugin_name.clone();
                let command = cmd.name.clone();
                self.register_with_context(
                    CommandSpec {
                        name: cmd.name.clone(),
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
            }
        }
        registered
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
                    Ok(body) => CommandEffect::SubmitPrompt(builtins::format_skill_prompt(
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

    /// Returns all registered command specifications in alphabetical order.
    pub fn specs(&self) -> Vec<&CommandSpec> {
        self.commands.values().map(|cmd| &cmd.spec).collect()
    }

    /// Dispatches a slash command input if `input` starts with `/`.
    ///
    /// Returns `None` for regular prompts that do not start with `/`.
    pub fn dispatch(&self, input: &str, ctx: &CommandContext<'_>) -> Option<CommandEffect> {
        self.dispatch_with_prefix(input, '/', ctx)
    }

    /// Dispatches a command input if `input` starts with `prefix`.
    ///
    /// Returns `None` for regular prompts that do not start with `prefix`.
    pub fn dispatch_with_prefix(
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
    pub fn dispatch_stateless(&self, input: &str) -> Option<CommandEffect> {
        self.dispatch_stateless_with_prefix(input, '/')
    }

    /// Dispatches a command with `prefix` and an empty default [`CommandContext`].
    pub fn dispatch_stateless_with_prefix(
        &self,
        input: &str,
        prefix: char,
    ) -> Option<CommandEffect> {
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
        self.dispatch_with_prefix(input, prefix, &ctx)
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

#[cfg(test)]
mod tests;
