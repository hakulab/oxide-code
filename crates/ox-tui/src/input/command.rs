//! Pluggable slash command registry shared by built-in and extension commands.

mod builtins;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::client::ReasoningEffort;
pub use ox_core::commands::{CommandExecution, CommandSource, CommandSpec, PluginCommandTarget};
use ox_core::commands::{
    PluginSuffixMatch, collect_manifest_plugin_commands, collect_qualified_plugin_commands,
    format_ambiguous_command_error, resolve_plugin_suffix,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginClient, PluginCommand};
use ox_core::skills::SkillRegistry;

use crate::app::TranscriptEntry;
use crate::input::overlay::Overlay;
use crate::render::markdown::CodeBlockSnippet;

pub struct CommandContext<'a> {
    pub entries: &'a [TranscriptEntry],
    pub model: &'a str,
    pub session_id: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    /// Current Unix timestamp in seconds.
    pub now_secs: u64,
    pub command_prefix: char,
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
pub enum MouseCaptureCmd {
    Toggle,
    Enable,
    Disable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCmd {
    Search,
    ClearProject,
    ClearAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCmd {
    Status,
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcurrencyCmd {
    Show,
    Set(Option<usize>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEffect {
    UnarchiveSession,
    OpenPalette,
    History(HistoryCmd),
    OpenRewind {
        /// Prefill the input composer with the rewound turn's prompt.
        prefill: bool,
    },
    SystemMessage(String),
    OpenHelp(Option<String>),
    OpenOverlay(Overlay),
    OpenContext,
    OpenModePicker,
    OpenCodeBlockPicker(Vec<CodeBlockSnippet>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEffect {
    Local(LocalEffect),
    Quit,
    Detach,
    ArchiveSession,
    ClearTranscript,
    /// Hides earlier turns without clearing history, keeping an optional number of recent turns.
    ClearScreen(Option<usize>),
    ListPeers,
    /// `Some(session_id)` switches directly, and `None` opens the session picker.
    OpenResume(Option<String>),
    SubmitPrompt {
        text: String,
        loaded_skills: Vec<String>,
        display_text: Option<String>,
    },
    /// Ephemeral read-only side question that does not modify conversation history.
    AskSideQuestion(String),
    /// Optional zero-based user turn index to fork at.
    Fork(Option<usize>),
    SideChat(SideChatCmd),
    DiffPane(DiffPaneCmd),
    MouseCapture(MouseCaptureCmd),
    OpenDoctor,
    Login {
        provider: Option<String>,
        device: bool,
        no_browser: bool,
    },
    Plugin(PluginCmd),
    /// Optional focus instruction for compaction.
    Compact(Option<String>),
    /// Request a read-only session recap card without mutating conversation history.
    Recap,
    /// `Some(name)` switches directly, and `None` opens the model picker.
    Model(Option<String>),
    /// `Some(name)` switches directly, and `None` opens the live-preview theme picker.
    Theme(Option<String>),
    /// `Some(level)` sets directly, and `None` opens the effort picker.
    Effort(Option<ReasoningEffort>),
    Concurrency(ConcurrencyCmd),
    SetSessionMode(SessionMode),
    CopyToClipboard(String),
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

impl CommandEffect {
    pub(crate) fn system_message(msg: impl Into<String>) -> Self {
        Self::Local(LocalEffect::SystemMessage(msg.into()))
    }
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

/// Slash command advertised by an attached daemon via ACP `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonCommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    pub description: String,
    pub usage: Option<String>,
    pub requires_args: bool,
    /// Authoritative plugin invocation target from `_meta` when backed by a daemon plugin.
    pub plugin_target: Option<PluginCommandTarget>,
}

#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, RegisteredCommand>,
    aliases: BTreeMap<String, String>,
    daemon_commands: BTreeSet<String>,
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
            requires_args: false,
            source: CommandSource::BuiltIn,
            execution: CommandExecution::Immediate,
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
        let plugin_commands = collect_manifest_plugin_commands(plugins);
        self.register_collected_plugin_commands(&plugin_commands)
    }

    /// Registers pre-collected `(plugin_name, commands)` pairs under `/<plugin>:<name>`, returning
    /// the count added.
    ///
    /// Invalid or duplicate declarations are logged and skipped.
    pub fn register_collected_plugin_commands(
        &mut self,
        plugin_commands: &[(String, Vec<PluginCommand>)],
    ) -> usize {
        let qualified = collect_qualified_plugin_commands(plugin_commands, |name| {
            self.commands.contains_key(name) || self.aliases.contains_key(name)
        });
        let registered = qualified.len();

        for cmd in qualified {
            self.register_plugin_command(
                cmd.qualified_name,
                cmd.description,
                cmd.usage,
                cmd.requires_args,
                cmd.target,
            );
        }

        registered
    }

    pub fn clear_plugin_commands(&mut self) {
        self.commands
            .retain(|_, cmd| !matches!(cmd.spec.source, CommandSource::Plugin(_)));
    }

    /// Replaces daemon-advertised slash commands without clobbering local TUI commands or aliases.
    pub fn replace_daemon_commands(&mut self, commands: Vec<DaemonCommandSpec>) -> usize {
        self.clear_daemon_commands();
        let mut registered = 0;
        for spec in commands {
            let name = spec.name.trim().trim_start_matches('/').to_owned();
            if name.is_empty()
                || self.commands.contains_key(&name)
                || self.aliases.contains_key(&name)
            {
                continue;
            }
            if let Some(target) = spec.plugin_target
                && !target.plugin.is_empty()
                && !target.command.is_empty()
            {
                self.register_plugin_command(
                    name.clone(),
                    spec.description,
                    spec.usage,
                    spec.requires_args,
                    target,
                );
            } else {
                let cmd_name = name.clone();
                self.register_with_context(
                    CommandSpec {
                        name: name.clone(),
                        description: spec.description,
                        usage: spec.usage,
                        requires_args: spec.requires_args,
                        source: CommandSource::Skill,
                        execution: CommandExecution::Queued,
                    },
                    move |args, _| {
                        let text = if args.is_empty() {
                            format!("/{cmd_name}")
                        } else {
                            format!("/{cmd_name} {args}")
                        };
                        CommandEffect::SubmitPrompt {
                            text,
                            loaded_skills: Vec::new(),
                            display_text: None,
                        }
                    },
                );
            }
            self.daemon_commands.insert(name);
            registered += 1;
        }
        registered
    }

    fn register_plugin_command(
        &mut self,
        name: String,
        description: String,
        usage: Option<String>,
        requires_args: bool,
        target: PluginCommandTarget,
    ) {
        let plugin = target.plugin.clone();
        let command = target.command.clone();
        self.register_with_context(
            CommandSpec {
                name,
                description,
                usage,
                requires_args,
                source: CommandSource::Plugin(target),
                execution: CommandExecution::Immediate,
            },
            move |args, _| CommandEffect::InvokePluginCommand {
                plugin: plugin.clone(),
                command: command.clone(),
                args: args.to_owned(),
            },
        );
    }

    /// Removes all previously registered daemon-advertised slash commands.
    pub fn clear_daemon_commands(&mut self) {
        for name in std::mem::take(&mut self.daemon_commands) {
            self.commands.remove(&name);
        }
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
                    requires_args: false,
                    source: CommandSource::Skill,
                    execution: CommandExecution::Queued,
                },
                move |args, ctx| match registry.load_body(&skill_name) {
                    Ok(body) => {
                        let prefix = ctx.command_prefix;
                        let display = if args.is_empty() {
                            format!("{prefix}{skill_name}")
                        } else {
                            format!("{prefix}{skill_name} {args}")
                        };
                        CommandEffect::SubmitPrompt {
                            text: ox_core::skills::format_skill_prompt(&skill_name, &body, args),
                            loaded_skills: vec![skill_name.clone()],
                            display_text: Some(display),
                        }
                    }

                    Err(err) => CommandEffect::system_message(format!(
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

    /// Dispatches `input` with `ctx.command_prefix`, returning `None` for regular prompts.
    ///
    /// Resolves exact commands and aliases first, then falls back to a unique plugin suffix
    /// (`<name>` after `:`), returning an ambiguity message if multiple plugins match.
    pub fn dispatch(&self, input: &str, ctx: &CommandContext<'_>) -> Option<CommandEffect> {
        let prefix = ctx.command_prefix;
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix(prefix)?;
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(cmd, tail)| (cmd, tail.trim()));

        if let Some(effect) = self.dispatch_by_name(name, args, ctx) {
            Some(effect)
        } else {
            Some(CommandEffect::system_message(format!(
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
        let canonical = self.aliases.get(name).map_or(name, String::as_str);
        if let Some(cmd) = self.commands.get(canonical) {
            return Some((cmd.handler)(args, ctx));
        }

        match resolve_plugin_suffix(name, self.commands.values().map(|cmd| (&cmd.spec, cmd))) {
            PluginSuffixMatch::Unique(single) => Some((single.handler)(args, ctx)),
            PluginSuffixMatch::None => None,
            PluginSuffixMatch::Ambiguous(matches) => Some(CommandEffect::system_message(
                format_ambiguous_command_error(ctx.command_prefix, name, &matches),
            )),
        }
    }

    #[cfg(test)]
    fn dispatch_stateless(&self, input: &str) -> Option<CommandEffect> {
        let ctx = CommandContext {
            entries: &[],
            model: "",
            session_id: None,
            cwd: None,
            now_secs: 0,
            command_prefix: '/',
        };
        self.dispatch(input, &ctx)
    }
}

#[cfg(test)]
mod tests;
