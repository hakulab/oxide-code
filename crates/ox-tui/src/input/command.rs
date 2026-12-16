//! Pluggable slash command registry shared by built-in and extension commands.

mod builtins;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::client::ReasoningEffort;
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginClient;
use ox_core::skills::SkillRegistry;

use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
use crate::render::markdown::CodeBlockSnippet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    BuiltIn,
    Skill,
    /// Carries the owning plugin name.
    Plugin(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    pub description: String,
    pub usage: Option<String>,
    pub source: CommandSource,
}

pub struct CommandContext<'a> {
    pub entries: &'a [TranscriptEntry],
    pub model: &'a str,
    pub session_id: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub keymap: &'a Keymap,
    pub registry: &'a CommandRegistry,
    /// Current Unix timestamp in seconds.
    pub now_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideChatCmd {
    /// Optional topic forks a new titled side-chat branch.
    Open(Option<String>),
    List,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffPaneCmd {
    Toggle,
    Close,
    Refresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCmd {
    Status,
    Reload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEffect {
    Quit,
    ClearTranscript,
    /// Hides earlier turns without clearing history, keeping an optional number of recent turns.
    ClearScreen(Option<usize>),
    OpenPalette,
    ListPeers,
    /// `Some(session_id)` switches directly, and `None` opens the session picker.
    OpenResume(Option<String>),
    OpenRewind {
        /// Prefill the input composer with the rewound turn's prompt.
        prefill: bool,
    },
    SystemMessage(String),
    MarkdownMessage(String),
    OpenOverlay(Overlay),
    SubmitPrompt(String),
    /// Ephemeral read-only side question that does not modify conversation history.
    AskSideQuestion(String),
    /// Optional zero-based user turn index to fork at.
    Fork(Option<usize>),
    SideChat(SideChatCmd),
    DiffPane(DiffPaneCmd),
    OpenDoctor,
    Plugin(PluginCmd),
    /// Optional focus instruction for compaction.
    Compact(Option<String>),
    OpenContext,
    /// `Some(name)` switches directly, and `None` opens the model picker.
    Model(Option<String>),
    /// `Some(name)` switches directly, and `None` opens the live-preview theme picker.
    Theme(Option<String>),
    /// `Some(level)` sets directly, and `None` opens the effort picker.
    Effort(Option<ReasoningEffort>),
    SetSessionMode(SessionMode),
    OpenModePicker,
    CopyToClipboard(String),
    OpenCodeBlockPicker(Vec<CodeBlockSnippet>),
    WriteFile {
        path: PathBuf,
        content: String,
    },
    InvokePluginCommand {
        plugin: String,
        /// Command name without the leading `/`.
        command: String,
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

#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, RegisteredCommand>,
    aliases: BTreeMap<String, String>,
}

impl CommandRegistry {
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        builtins::register_builtins(&mut registry);
        registry
    }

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

    pub fn register_alias(&mut self, alias: impl Into<String>, target: impl Into<String>) {
        self.aliases.insert(alias.into(), target.into());
    }

    /// Registers plugin commands under `/<plugin>:<name>`, returning the count added.
    ///
    /// Invalid or duplicate declarations are logged and skipped.
    pub fn register_plugin_commands(&mut self, plugins: &[Arc<PluginClient>]) -> usize {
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
                continue;
            }

            let mut seen_in_plugin = HashSet::new();
            for cmd in &manifest.commands {
                let Some(qualified) = qualify_plugin_command(&plugin_name, &plugin_ns, &cmd.name)
                else {
                    continue;
                };

                if !seen_in_plugin.insert(qualified.clone()) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate command declaration in plugin manifest"
                    );
                    continue;
                }

                if self.commands.contains_key(&qualified) || self.aliases.contains_key(&qualified) {
                    tracing::warn!(
                        plugin = %plugin_name,
                        command = %qualified,
                        "skipping duplicate qualified plugin command"
                    );
                    continue;
                }

                let usage = format_command_usage(&cmd.arguments);
                let plugin = plugin_name.clone();
                let command = cmd.name.clone();
                self.register_with_context(
                    CommandSpec {
                        name: qualified,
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

    pub fn clear_plugin_commands(&mut self) {
        self.commands
            .retain(|_, cmd| !matches!(cmd.spec.source, CommandSource::Plugin(_)));
    }

    /// Registers `user_invocable` skills as `/<name>`, skipping collisions with existing commands
    /// or aliases. Returns the count added.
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

    /// Returns all registered command specifications in alphabetical order.
    pub fn specs(&self) -> Vec<&CommandSpec> {
        self.commands.values().map(|cmd| &cmd.spec).collect()
    }

    /// Dispatches `input` if it starts with `prefix`, returning `None` for regular prompts.
    ///
    /// Resolves exact commands and aliases first, then falls back to a unique plugin suffix
    /// (`<name>` after `:`), returning an ambiguity message if multiple plugins match.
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

        if let Some(effect) = self.dispatch_with_prefix(name, args, prefix, ctx) {
            Some(effect)
        } else {
            Some(CommandEffect::SystemMessage(format!(
                "unknown command: {prefix}{name} (try {prefix}help)"
            )))
        }
    }

    pub fn dispatch_by_name(
        &self,
        name: &str,
        args: &str,
        ctx: &CommandContext<'_>,
    ) -> Option<CommandEffect> {
        self.dispatch_with_prefix(name, args, '/', ctx)
    }

    fn dispatch_with_prefix(
        &self,
        name: &str,
        args: &str,
        prefix: char,
        ctx: &CommandContext<'_>,
    ) -> Option<CommandEffect> {
        let canonical = self.aliases.get(name).map_or(name, String::as_str);
        if let Some(cmd) = self.commands.get(canonical) {
            return Some((cmd.handler)(args, ctx));
        }

        if name.is_empty() || name.contains(':') {
            return None;
        }

        let matches: Vec<&RegisteredCommand> = self
            .commands
            .values()
            .filter(|cmd| {
                matches!(cmd.spec.source, CommandSource::Plugin(_))
                    && cmd
                        .spec
                        .name
                        .split_once(':')
                        .is_some_and(|(_, suffix)| suffix == name)
            })
            .collect();

        match matches.as_slice() {
            [single] => Some((single.handler)(args, ctx)),
            [] => None,
            many => {
                let list = many
                    .iter()
                    .map(|cmd| format!("{prefix}{}", cmd.spec.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(CommandEffect::SystemMessage(format!(
                    "Ambiguous command `{prefix}{name}`, matches: {list}."
                )))
            }
        }
    }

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

#[cfg(test)]
mod tests;
