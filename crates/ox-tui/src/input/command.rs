//! Pluggable slash command registry shared by built-in and extension commands.

mod builtins;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::client::ReasoningEffort;
pub use ox_core::commands::{CommandExecution, CommandSource, CommandSpec};
use ox_core::commands::{
    PluginSuffixMatch, collect_qualified_plugin_commands, format_ambiguous_command_error,
    resolve_plugin_suffix,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginClient;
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
    },
    /// Ephemeral read-only side question that does not modify conversation history.
    AskSideQuestion(String),
    /// Optional zero-based user turn index to fork at.
    Fork(Option<usize>),
    SideChat(SideChatCmd),
    DiffPane(DiffPaneCmd),
    MouseCapture(MouseCaptureCmd),
    OpenDoctor,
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
        let plugin_commands: Vec<_> = plugins
            .iter()
            .map(|client| {
                let manifest = client.manifest();
                (manifest.name.clone(), manifest.commands.clone())
            })
            .collect();
        let qualified = collect_qualified_plugin_commands(&plugin_commands, |name| {
            self.commands.contains_key(name) || self.aliases.contains_key(name)
        });
        let registered = qualified.len();

        for cmd in qualified {
            let plugin = cmd.plugin_name.clone();
            let command = cmd.command_name;
            self.register_with_context(
                CommandSpec {
                    name: cmd.qualified_name,
                    description: cmd.description,
                    usage: cmd.usage,
                    source: CommandSource::Plugin(cmd.plugin_name),
                    execution: CommandExecution::Immediate,
                },
                move |args, _| CommandEffect::InvokePluginCommand {
                    plugin: plugin.clone(),
                    command: command.clone(),
                    args: args.to_owned(),
                },
            );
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
                    execution: CommandExecution::Queued,
                },
                move |args, _| match registry.load_body(&skill_name) {
                    Ok(body) => CommandEffect::SubmitPrompt {
                        text: ox_core::skills::format_skill_prompt(&skill_name, &body, args),
                        loaded_skills: vec![skill_name.clone()],
                    },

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

        match resolve_plugin_suffix(name, self.commands.values().map(|cmd| (&cmd.spec, cmd))) {
            PluginSuffixMatch::Unique(single) => Some((single.handler)(args, ctx)),
            PluginSuffixMatch::None => None,
            PluginSuffixMatch::Ambiguous(matches) => Some(CommandEffect::system_message(
                format_ambiguous_command_error(prefix, name, &matches),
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
        self.dispatch(input, '/', &ctx)
    }
}

#[cfg(test)]
mod tests;
