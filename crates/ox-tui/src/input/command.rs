//! Pluggable slash command registry shared by built-in and extension commands.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::plugin::PluginClient;
use ox_core::skills::SkillRegistry;
use ox_core::state::UsageSummary;

use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
use crate::render::markdown::CodeBlockSnippet;
use crate::transcript::{
    ExportMetadata, default_export_filename, format_transcript_markdown, last_assistant_message,
    latest_assistant_code_blocks,
};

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
        registry.register("clear", "Clear transcript and conversation history", |_| {
            CommandEffect::ClearTranscript
        });
        registry.register(
            "clear-screen",
            "Redraw screen and hide earlier turns (keeps history)",
            |args| {
                if args.is_empty() {
                    CommandEffect::ClearScreen(None)
                } else if let Ok(keep) = args.parse::<usize>() {
                    CommandEffect::ClearScreen(Some(keep))
                } else {
                    CommandEffect::SystemMessage(format!(
                        "invalid turn count for /clear-screen: {args}"
                    ))
                }
            },
        );
        registry.register(
            "compact",
            "Compact conversation history ([focus])",
            handle_compact_command,
        );
        registry.register_with_context(
            CommandSpec {
                name: "copy".into(),
                description: "Copy last assistant message or a code block to clipboard".into(),
                usage: Some("[code [n]]".into()),
                source: CommandSource::BuiltIn,
            },
            handle_copy_command,
        );
        registry.register_with_context(
            CommandSpec {
                name: "export".into(),
                description: "Export conversation transcript to a Markdown file".into(),
                usage: Some("[path]".into()),
                source: CommandSource::BuiltIn,
            },
            handle_export_command,
        );
        registry.register(
            "fork",
            "Fork the active session (optionally up to a user turn index)",
            |args| {
                if args.is_empty() {
                    CommandEffect::Fork(None)
                } else if let Ok(turn) = args.parse::<usize>() {
                    CommandEffect::Fork(Some(turn))
                } else {
                    CommandEffect::SystemMessage(format!("invalid turn index for /fork: {args}"))
                }
            },
        );
        registry.register_with_context(
            CommandSpec {
                name: "help".into(),
                description: "Show available slash commands and keybindings".into(),
                usage: None,
                source: CommandSource::BuiltIn,
            },
            |_, ctx| CommandEffect::MarkdownMessage(ctx.registry.format_help_markdown(ctx.keymap)),
        );
        registry.register("palette", "Open searchable command palette", |_| {
            CommandEffect::OpenPalette
        });
        registry.register(
            "rewind",
            "Rewind conversation to an earlier user turn",
            |args| match args {
                "" => CommandEffect::OpenRewind { prefill: true },
                "--no-prefill" => CommandEffect::OpenRewind { prefill: false },
                other => CommandEffect::SystemMessage(format!(
                    "unknown option for /rewind: {other} (usage: /rewind [--no-prefill])"
                )),
            },
        );
        registry.register_with_context(
            CommandSpec {
                name: "stats".into(),
                description: "Show token usage statistics ([day|week|month|all])".into(),
                usage: Some("[day|week|month|all]".into()),
                source: CommandSource::BuiltIn,
            },
            |args, _| match args {
                "" | "all" => CommandEffect::ShowStats(StatsRange::All),
                "day" => CommandEffect::ShowStats(StatsRange::Day),
                "week" => CommandEffect::ShowStats(StatsRange::Week),
                "month" => CommandEffect::ShowStats(StatsRange::Month),
                other => CommandEffect::SystemMessage(format!(
                    "unknown range for /stats: {other} (usage: /stats [day|week|month|all])"
                )),
            },
        );
        registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
        registry.register_alias("exit", "quit");
        registry.register_alias("q", "quit");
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
                    Ok(body) => {
                        CommandEffect::SubmitPrompt(format_skill_prompt(&skill_name, &body, args))
                    }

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

/// Formats a [`UsageSummary`] for `range` as a Markdown report with totals and per-model breakdown.
#[must_use]
pub fn format_usage_summary_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = format!("## Usage Statistics ({})", range.label());
    if summary.turns == 0 {
        return format!("{heading}\n\nNo usage recorded for this period.");
    }

    let mut lines = vec![
        heading,
        String::new(),
        "| Metric | Value |".to_owned(),
        "| --- | --- |".to_owned(),
        format!("| Turns | {} |", format_count(summary.turns)),
        format!("| Input tokens | {} |", format_count(summary.input_tokens)),
        format!(
            "| Output tokens | {} |",
            format_count(summary.output_tokens)
        ),
        format!(
            "| Cache read | {} |",
            format_count(summary.cache_read_tokens)
        ),
        format!(
            "| Cache write | {} |",
            format_count(summary.cache_write_tokens)
        ),
        String::new(),
        "### By Model".to_owned(),
        String::new(),
        "| Model | Turns | Input | Output | Cache Read | Cache Write |".to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];

    for model in &summary.by_model {
        lines.push(format!(
            "| `{}` | {} | {} | {} | {} | {} |",
            model.model,
            format_count(model.turns),
            format_count(model.input_tokens),
            format_count(model.output_tokens),
            format_count(model.cache_read_tokens),
            format_count(model.cache_write_tokens),
        ));
    }

    lines.join("\n")
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn handle_compact_command(args: &str) -> CommandEffect {
    let focus = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Compact(focus)
}

fn handle_copy_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) => match last_assistant_message(ctx.entries) {
            Some(text) => CommandEffect::CopyToClipboard(text.to_owned()),
            None => CommandEffect::SystemMessage("Nothing to copy yet".into()),
        },

        (Some("code"), None, _) => resolve_copy_code_block(ctx.entries, None),

        (Some("code"), Some(num), None) => match num.parse::<usize>() {
            Ok(index) if index >= 1 => resolve_copy_code_block(ctx.entries, Some(index)),
            _ => CommandEffect::SystemMessage(format!(
                "invalid code block index for /copy code: {num} (expected a positive integer)"
            )),
        },

        _ => CommandEffect::SystemMessage(format!(
            "invalid arguments for /copy: {args} (usage: /copy [code [n]])"
        )),
    }
}

fn resolve_copy_code_block(entries: &[TranscriptEntry], index: Option<usize>) -> CommandEffect {
    let Some(blocks) = latest_assistant_code_blocks(entries) else {
        return CommandEffect::SystemMessage("No code blocks found".into());
    };

    if let Some(one_based) = index {
        return match one_based.checked_sub(1).and_then(|idx| blocks.get(idx)) {
            Some(block) => CommandEffect::CopyToClipboard(block.code.clone()),
            None => CommandEffect::SystemMessage(format!(
                "Code block #{one_based} not found (available: 1..={})",
                blocks.len()
            )),
        };
    }

    if blocks.len() == 1 {
        return CommandEffect::CopyToClipboard(blocks[0].code.clone());
    }

    CommandEffect::OpenCodeBlockPicker(blocks)
}

fn handle_export_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let meta = ExportMetadata {
        model: ctx.model,
        session_id: ctx.session_id,
    };
    let Some(content) = format_transcript_markdown(ctx.entries, &meta) else {
        return CommandEffect::SystemMessage("Nothing to export yet".into());
    };

    let raw_path = if args.is_empty() {
        PathBuf::from(default_export_filename(ctx.session_id, ctx.now_secs))
    } else {
        PathBuf::from(args)
    };
    let path = if raw_path.is_relative() {
        ctx.cwd.map_or(raw_path.clone(), |cwd| cwd.join(&raw_path))
    } else {
        raw_path
    };

    CommandEffect::WriteFile { path, content }
}

/// Formats a `<skill name="...">` XML block with trimmed body content.
#[must_use]
pub(crate) fn format_skill_block(name: &str, body: &str) -> String {
    let body = body.trim();
    indoc::formatdoc! {"
        <skill name=\"{name}\">
        {body}
        </skill>
    "}
    .trim_end()
    .to_owned()
}

fn format_skill_prompt(name: &str, body: &str, args: &str) -> String {
    let block = format_skill_block(name, body);
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

#[cfg(test)]
mod tests {
    use crate::input::keymap::{CommandId, KeyChord, Keymap};
    use crate::input::overlay::Overlay;

    use super::{CommandEffect, CommandRegistry};

    #[test]
    fn with_builtins_dispatches_help_palette_clear_quit_aliases_and_unknown() {
        let registry = CommandRegistry::with_builtins();

        assert_eq!(registry.dispatch_stateless("hello"), None);
        assert!(matches!(
            registry.dispatch_stateless("/help"),
            Some(CommandEffect::MarkdownMessage(md)) if md.contains("## Slash Commands")
        ));
        assert_eq!(
            registry.dispatch_stateless("/palette"),
            Some(CommandEffect::OpenPalette)
        );
        assert_eq!(
            registry.dispatch_stateless("/rewind"),
            Some(CommandEffect::OpenRewind { prefill: true })
        );
        assert_eq!(
            registry.dispatch_stateless("/rewind --no-prefill"),
            Some(CommandEffect::OpenRewind { prefill: false })
        );
        assert_eq!(
            registry.dispatch_stateless("/rewind --bad"),
            Some(CommandEffect::SystemMessage(
                "unknown option for /rewind: --bad (usage: /rewind [--no-prefill])".into()
            ))
        );
        assert_eq!(
            registry.dispatch_stateless("/quit"),
            Some(CommandEffect::Quit)
        );
        assert_eq!(
            registry.dispatch_stateless("/exit"),
            Some(CommandEffect::Quit)
        );
        assert_eq!(registry.dispatch_stateless("/q"), Some(CommandEffect::Quit));
        assert_eq!(
            registry.dispatch_stateless("/clear"),
            Some(CommandEffect::ClearTranscript)
        );
        assert_eq!(
            registry.dispatch_stateless("/clear-screen"),
            Some(CommandEffect::ClearScreen(None))
        );
        assert_eq!(
            registry.dispatch_stateless("/clear-screen 3"),
            Some(CommandEffect::ClearScreen(Some(3)))
        );
        assert_eq!(
            registry.dispatch_stateless("/clear-screen nope"),
            Some(CommandEffect::SystemMessage(
                "invalid turn count for /clear-screen: nope".into()
            ))
        );
        assert_eq!(
            registry.dispatch_stateless("/nope"),
            Some(CommandEffect::SystemMessage(
                "unknown command: /nope (try /help)".into()
            ))
        );
    }

    #[test]
    fn format_help_markdown_reflects_active_keymap_and_unbound_actions() {
        let registry = CommandRegistry::with_builtins();
        let mut keymap = Keymap::default();
        keymap.unbind_command(CommandId::Quit);
        keymap.bind(KeyChord::ctrl('q'), CommandId::Quit);
        keymap.unbind_command(CommandId::ToggleExpand);

        let help = registry.format_help_markdown(&keymap);
        assert!(help.contains("## Slash Commands"));
        assert!(help.contains("| `/palette` | Open searchable command palette |"));
        assert!(help.contains("| `/quit` (`/exit`, `/q`) | Exit the TUI |"));
        assert!(help.contains("## Keybindings"));
        assert!(help.contains("| `quit` | `Ctrl+Q` | Quit |"));
        assert!(help.contains("| `toggle-expand` | *(unbound)* | Toggle tool output |"));
    }

    #[test]
    fn register_allows_custom_commands_and_overlays() {
        let mut registry = CommandRegistry::with_builtins();
        registry.register("pick", "Open a selector overlay", |args| {
            CommandEffect::OpenOverlay(Overlay::select(args, vec!["one".into(), "two".into()]))
        });

        assert_eq!(
            registry.dispatch_stateless("/pick Choose"),
            Some(CommandEffect::OpenOverlay(Overlay::select(
                "Choose",
                vec!["one".into(), "two".into()]
            )))
        );
        assert!(registry.specs().iter().any(|spec| spec.name == "pick"));
    }

    #[test]
    fn register_alias_and_aliases_for_resolve_custom_and_help_aliases() {
        let mut registry = CommandRegistry::with_builtins();
        registry.register("pick", "Open a selector overlay", |args| {
            CommandEffect::OpenOverlay(Overlay::select(args, vec!["one".into(), "two".into()]))
        });
        registry.register_alias("p", "pick");
        registry.register_alias("choose", "pick");
        registry.register_alias("h", "help");
        registry.register_alias("dangling", "missing");

        assert_eq!(registry.aliases_for("quit"), vec!["exit", "q"]);
        assert_eq!(registry.aliases_for("pick"), vec!["choose", "p"]);
        assert_eq!(registry.aliases_for("clear"), [] as [&str; 0]);

        assert_eq!(
            registry.dispatch_stateless("/p Choose"),
            Some(CommandEffect::OpenOverlay(Overlay::select(
                "Choose",
                vec!["one".into(), "two".into()]
            )))
        );

        assert!(matches!(
            registry.dispatch_stateless("/h"),
            Some(CommandEffect::MarkdownMessage(md)) if md.contains("## Slash Commands")
        ));
        let help = registry.format_help_markdown(&Keymap::default());
        assert!(help.contains("`/help` (`/h`)"));
        assert!(help.contains("`/pick` (`/choose`, `/p`)"));

        assert_eq!(
            registry.dispatch_stateless("/dangling"),
            Some(CommandEffect::SystemMessage(
                "unknown command: /dangling (try /help)".into()
            ))
        );
    }

    fn write_test_skill(root: &std::path::Path, dir: &str, content: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join(ox_core::skills::SKILL_FILENAME), content)
            .expect("write SKILL.md");
    }

    fn write_sample_skills(root: &std::path::Path) {
        use indoc::indoc;

        for (dir, content) in [
            (
                "review",
                indoc! {"
                    ---
                    name: review
                    description: Review changes for correctness
                    ---

                    Inspect all modified files carefully.
                "},
            ),
            (
                "always-on",
                indoc! {"
                    ---
                    name: always-on
                    description: Always active skill
                    activation: always
                    ---

                    Always active body.
                "},
            ),
            (
                "hidden",
                indoc! {"
                    ---
                    name: hidden
                    description: Hidden on-demand skill
                    user_invocable: false
                    ---

                    Hidden body.
                "},
            ),
            (
                "help",
                indoc! {"
                    ---
                    name: help
                    description: Collides with built-in command
                    ---

                    Shadowed body.
                "},
            ),
            (
                "exit",
                indoc! {"
                    ---
                    name: exit
                    description: Collides with built-in alias
                    ---

                    Shadowed alias body.
                "},
            ),
        ] {
            write_test_skill(root, dir, content);
        }
    }

    #[test]
    fn register_skills_exposes_user_invocable_skills_skips_collisions_and_formats_prompts() {
        use std::sync::Arc;

        use indoc::indoc;
        use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
        use tempfile::TempDir;

        let temp = TempDir::new().expect("tempdir");
        write_sample_skills(temp.path());

        let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
        let mut registry = CommandRegistry::with_builtins();
        assert_eq!(registry.register_skills(&skills), 1);

        assert_eq!(
            registry.dispatch_stateless("/exit"),
            Some(CommandEffect::Quit)
        );
        let help = registry.format_help_markdown(&Keymap::default());
        assert!(help.contains("`/review`"));
        assert!(help.contains("Review changes for correctness"));
        assert!(!help.contains("`/always-on`"));
        assert!(!help.contains("`/hidden`"));

        assert_eq!(
            registry.dispatch_stateless("/review"),
            Some(CommandEffect::SubmitPrompt(
                indoc! {"
                    <skill name=\"review\">
                    Inspect all modified files carefully.
                    </skill>
                "}
                .trim_end()
                .into()
            ))
        );
        assert_eq!(
            registry.dispatch_stateless("/review focus on error handling"),
            Some(CommandEffect::SubmitPrompt(
                indoc! {"
                    <skill name=\"review\">
                    Inspect all modified files carefully.
                    </skill>

                    focus on error handling
                "}
                .trim_end()
                .into()
            ))
        );

        std::fs::remove_file(temp.path().join("review").join(SKILL_FILENAME))
            .expect("remove skill file");
        let Some(CommandEffect::SystemMessage(err)) = registry.dispatch_stateless("/review") else {
            panic!("expected error system message");
        };
        assert!(err.contains("failed to load skill `review`"));
    }

    #[test]
    fn compact_slash_command_parses_optional_focus() {
        let registry = CommandRegistry::with_builtins();
        assert_eq!(
            registry.dispatch_stateless("/compact"),
            Some(CommandEffect::Compact(None))
        );
        assert_eq!(
            registry.dispatch_stateless("/compact   preserve error handling details  "),
            Some(CommandEffect::Compact(Some(
                "preserve error handling details".into()
            )))
        );
    }

    #[test]
    fn fork_slash_command_parses_optional_turn_index() {
        let registry = CommandRegistry::with_builtins();
        assert_eq!(
            registry.dispatch_stateless("/fork"),
            Some(CommandEffect::Fork(None))
        );
        assert_eq!(
            registry.dispatch_stateless("/fork 1"),
            Some(CommandEffect::Fork(Some(1)))
        );
        assert_eq!(
            registry.dispatch_stateless("/fork nope"),
            Some(CommandEffect::SystemMessage(
                "invalid turn index for /fork: nope".into()
            ))
        );
    }

    #[test]
    fn stats_slash_command_parses_ranges_and_rejects_unknown() {
        use super::StatsRange;

        let registry = CommandRegistry::with_builtins();
        assert_eq!(
            registry.dispatch_stateless("/stats"),
            Some(CommandEffect::ShowStats(StatsRange::All))
        );
        assert_eq!(
            registry.dispatch_stateless("/stats day"),
            Some(CommandEffect::ShowStats(StatsRange::Day))
        );
        assert_eq!(
            registry.dispatch_stateless("/stats week"),
            Some(CommandEffect::ShowStats(StatsRange::Week))
        );
        assert_eq!(
            registry.dispatch_stateless("/stats month"),
            Some(CommandEffect::ShowStats(StatsRange::Month))
        );
        assert_eq!(
            registry.dispatch_stateless("/stats all"),
            Some(CommandEffect::ShowStats(StatsRange::All))
        );
        assert_eq!(
            registry.dispatch_stateless("/stats year"),
            Some(CommandEffect::SystemMessage(
                "unknown range for /stats: year (usage: /stats [day|week|month|all])".into()
            ))
        );
    }

    #[test]
    fn format_usage_summary_markdown_renders_empty_and_populated_tables() {
        use ox_core::state::{ModelUsageSummary, UsageSummary};

        use super::{StatsRange, format_usage_summary_markdown};

        let empty = format_usage_summary_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(empty.contains("## Usage Statistics (Last 24 hours)"));
        assert!(empty.contains("No usage recorded for this period."));

        let summary = UsageSummary {
            turns: 3,
            input_tokens: 1_250,
            output_tokens: 450,
            cache_read_tokens: 100,
            cache_write_tokens: 50,
            cost_micros: 0,
            by_model: vec![ModelUsageSummary {
                model: "gemini-4-hydrogen".into(),
                turns: 3,
                input_tokens: 1_250,
                output_tokens: 450,
                cache_read_tokens: 100,
                cache_write_tokens: 50,
                cost_micros: 0,
            }],
        };

        let rendered = format_usage_summary_markdown(StatsRange::All, &summary);
        assert!(rendered.contains("## Usage Statistics (All time)"));
        assert!(rendered.contains("| Turns | 3 |"));
        assert!(rendered.contains("| Input tokens | 1,250 |"));
        assert!(rendered.contains("| Output tokens | 450 |"));
        assert!(rendered.contains("| `gemini-4-hydrogen` | 3 | 1,250 | 450 | 100 | 50 |"));
    }

    #[test]
    fn stats_range_since_ms_computes_windows_and_saturates() {
        use super::StatsRange;

        const DAY_MS: i64 = 24 * 60 * 60 * 1000;
        let now = 40 * DAY_MS;
        assert_eq!(StatsRange::Day.since_ms(now), Some(39 * DAY_MS));
        assert_eq!(StatsRange::Week.since_ms(now), Some(33 * DAY_MS));
        assert_eq!(StatsRange::Month.since_ms(now), Some(10 * DAY_MS));
        assert_eq!(StatsRange::All.since_ms(now), None);

        assert_eq!(StatsRange::Day.since_ms(0), Some(-DAY_MS));
        assert_eq!(StatsRange::Day.since_ms(i64::MIN), Some(i64::MIN));
        assert_eq!(StatsRange::Month.since_ms(i64::MIN), Some(i64::MIN));
    }

    #[test]
    fn copy_slash_command_parses_message_and_code_block_variants() {
        use indoc::indoc;

        use crate::app::TranscriptEntry;
        use crate::input::command::CommandContext;

        let registry = CommandRegistry::with_builtins();
        let keymap = Keymap::default();
        let entries = vec![TranscriptEntry::Assistant(
            indoc! {"
                ```rust
                fn one() {}
                ```

                ```python
                def two(): pass
                ```
            "}
            .into(),
        )];
        let ctx = CommandContext {
            entries: &entries,
            model: "claude-sonnet",
            session_id: None,
            cwd: None,
            keymap: &keymap,
            registry: &registry,
            now_secs: 0,
        };

        assert!(matches!(
            registry.dispatch("/copy", &ctx),
            Some(CommandEffect::CopyToClipboard(text)) if text.contains("fn one()")
        ));
        assert!(matches!(
            registry.dispatch("/copy code", &ctx),
            Some(CommandEffect::OpenCodeBlockPicker(blocks)) if blocks.len() == 2
        ));
        assert_eq!(
            registry.dispatch("/copy code 2", &ctx),
            Some(CommandEffect::CopyToClipboard("def two(): pass\n".into()))
        );
        assert!(matches!(
            registry.dispatch("/copy code 0", &ctx),
            Some(CommandEffect::SystemMessage(msg)) if msg.contains("invalid code block index")
        ));
        assert!(matches!(
            registry.dispatch("/copy invalid", &ctx),
            Some(CommandEffect::SystemMessage(msg)) if msg.contains("usage: /copy [code [n]]")
        ));
    }

    #[test]
    fn export_slash_command_handles_empty_default_and_explicit_paths() {
        use std::path::{Path, PathBuf};

        use crate::app::TranscriptEntry;
        use crate::input::command::CommandContext;

        let registry = CommandRegistry::with_builtins();
        let keymap = Keymap::default();
        let empty_ctx = CommandContext {
            entries: &[],
            model: "claude-sonnet",
            session_id: None,
            cwd: None,
            keymap: &keymap,
            registry: &registry,
            now_secs: 1_700_000_000,
        };
        assert_eq!(
            registry.dispatch("/export", &empty_ctx),
            Some(CommandEffect::SystemMessage("Nothing to export yet".into()))
        );

        let entries = vec![
            TranscriptEntry::User("hello".into()),
            TranscriptEntry::Assistant("world".into()),
        ];
        let ctx = CommandContext {
            entries: &entries,
            model: "claude-sonnet",
            session_id: Some("session-1234567890"),
            cwd: Some(Path::new("/work")),
            keymap: &keymap,
            registry: &registry,
            now_secs: 1_700_000_000,
        };

        let Some(CommandEffect::WriteFile { path, content }) = registry.dispatch("/export", &ctx)
        else {
            panic!("expected WriteFile effect");
        };
        assert_eq!(path, PathBuf::from("/work/ox-export-session-.md"));
        assert!(content.contains("## User\n\nhello"));
        assert!(content.contains("## Assistant\n\nworld"));

        let Some(CommandEffect::WriteFile { path, .. }) =
            registry.dispatch("/export out/chat.md", &ctx)
        else {
            panic!("expected WriteFile effect for relative path");
        };
        assert_eq!(path, PathBuf::from("/work/out/chat.md"));

        let Some(CommandEffect::WriteFile { path, .. }) =
            registry.dispatch("/export /tmp/chat.md", &ctx)
        else {
            panic!("expected WriteFile effect for absolute path");
        };
        assert_eq!(path, PathBuf::from("/tmp/chat.md"));
    }

    async fn mock_plugin(
        name: &str,
        commands: Vec<ox_core::plugin::PluginCommand>,
    ) -> std::sync::Arc<ox_core::plugin::PluginClient> {
        use std::sync::Arc;
        use std::time::Duration;

        use ox_core::plugin::{NoopHostCallback, PluginClient, PluginManifest};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let (client_io, server_io) = tokio::io::duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let manifest = PluginManifest {
            name: name.into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands,
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
        };
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": manifest,
                });
                let mut raw = serde_json::to_string(&resp).expect("serialize");
                raw.push('\n');
                _ = server_write.write_all(raw.as_bytes()).await;
                _ = server_write.flush().await;
            }
        });
        Arc::new(
            PluginClient::from_io(
                client_read,
                client_write,
                serde_json::Value::Null,
                Duration::from_secs(2),
                Arc::new(NoopHostCallback),
            )
            .await
            .expect("connect mock plugin"),
        )
    }

    #[tokio::test]
    async fn register_plugin_commands_overrides_stats_but_protects_core_builtins() {
        use ox_core::plugin::PluginCommand;

        use super::CommandSource;

        let stats_plugin = mock_plugin(
            "ox-stats",
            vec![
                PluginCommand {
                    name: "stats".into(),
                    description: "Custom stats report".into(),
                    default_keybinding: None,
                    arguments: Vec::new(),
                },
                PluginCommand {
                    name: "help".into(),
                    description: "Attempted help shadow".into(),
                    default_keybinding: None,
                    arguments: Vec::new(),
                },
                PluginCommand {
                    name: "export".into(),
                    description: "Attempted export shadow".into(),
                    default_keybinding: None,
                    arguments: Vec::new(),
                },
            ],
        )
        .await;

        let mut registry = CommandRegistry::with_builtins();
        assert_eq!(registry.register_plugin_commands(&[stats_plugin]), 1);

        assert_eq!(
            registry.dispatch_stateless("/stats week"),
            Some(CommandEffect::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "week".into(),
            })
        );
        assert!(matches!(
            registry.dispatch_stateless("/help"),
            Some(CommandEffect::MarkdownMessage(_))
        ));
        assert_eq!(
            registry
                .specs()
                .into_iter()
                .find(|spec| spec.name == "stats")
                .map(|spec| &spec.source),
            Some(&CommandSource::Plugin("ox-stats".into()))
        );
        assert_eq!(
            registry
                .specs()
                .into_iter()
                .find(|spec| spec.name == "export")
                .map(|spec| &spec.source),
            Some(&CommandSource::BuiltIn)
        );
    }
}
