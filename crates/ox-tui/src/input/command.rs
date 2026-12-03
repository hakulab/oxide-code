//! Pluggable slash command registry shared by built-in and extension commands.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use ox_core::skills::SkillRegistry;

use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;

/// Metadata describing a registered slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading `/`.
    pub name: String,
    /// Short one-line description shown in `/help`.
    pub description: String,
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
    /// Render the dynamic Markdown `/help` reference from active commands and keybindings.
    ShowHelp,
    /// Open the searchable command palette overlay.
    OpenPalette,
    /// Open the interactive rewind picker overlay.
    OpenRewind {
        /// Whether to prefill the input composer with the rewound turn's prompt.
        prefill: bool,
    },
    /// Append a system message to the transcript.
    SystemMessage(String),
    /// Open an inline [`Overlay`] primitive.
    OpenOverlay(Overlay),
    /// Submit a prompt to the agent (for example, from a user-invocable skill slash command).
    SubmitPrompt(String),
    /// Fork the active session, optionally up to a zero-based user turn index.
    Fork(Option<usize>),
}

type CommandHandler = Arc<dyn Fn(&str) -> CommandEffect + Send + Sync>;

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
        registry.register(
            "help",
            "Show available slash commands and keybindings",
            |_| CommandEffect::ShowHelp,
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
        registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
        registry.register_alias("exit", "quit");
        registry.register_alias("q", "quit");
        registry
    }

    /// Registers or replaces a slash command.
    pub fn register<F>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) where
        F: Fn(&str) -> CommandEffect + Send + Sync + 'static,
    {
        let name = name.into();
        let spec = CommandSpec {
            name: name.clone(),
            description: description.into(),
        };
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

    /// Registers all `user_invocable` skills from `skills` as `/<name>` slash commands.
    ///
    /// Skills whose name collides with an already-registered command or alias are skipped so
    /// built-in commands cannot be shadowed. Returns the number of newly registered skill commands.
    pub fn register_skills(&mut self, skills: &Arc<SkillRegistry>) -> usize {
        let mut registered = 0;
        for skill in skills.user_invocable() {
            if self.commands.contains_key(&skill.name) || self.aliases.contains_key(&skill.name) {
                continue;
            }

            let skill_name = skill.name.clone();
            let registry = Arc::clone(skills);
            self.register(
                skill.name.clone(),
                skill.description.clone(),
                move |args| match registry.load_body(&skill_name) {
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
    pub fn dispatch(&self, input: &str) -> Option<CommandEffect> {
        self.dispatch_with_prefix(input, '/')
    }

    /// Dispatches a command input if `input` starts with `prefix`.
    ///
    /// Returns `None` for regular prompts that do not start with `prefix`.
    pub fn dispatch_with_prefix(&self, input: &str, prefix: char) -> Option<CommandEffect> {
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix(prefix)?;
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(cmd, tail)| (cmd, tail.trim()));
        let canonical = self.aliases.get(name).map_or(name, String::as_str);

        if let Some(cmd) = self.commands.get(canonical) {
            Some((cmd.handler)(args))
        } else {
            Some(CommandEffect::SystemMessage(format!(
                "unknown command: {prefix}{name} (try {prefix}help)"
            )))
        }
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
            let chords = keymap.chords_for(action);
            let keys = if chords.is_empty() {
                "*(unbound)*".to_owned()
            } else {
                chords
                    .into_iter()
                    .map(|chord| format!("`{chord}`"))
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

fn format_skill_prompt(name: &str, body: &str, args: &str) -> String {
    let body = body.trim();
    if args.is_empty() {
        indoc::formatdoc! {"
            <skill name=\"{name}\">
            {body}
            </skill>
        "}
        .trim_end()
        .to_owned()
    } else {
        indoc::formatdoc! {"
            <skill name=\"{name}\">
            {body}
            </skill>

            {args}
        "}
        .trim_end()
        .to_owned()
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

        assert_eq!(registry.dispatch("hello"), None);
        assert_eq!(registry.dispatch("/help"), Some(CommandEffect::ShowHelp));
        assert_eq!(
            registry.dispatch("/palette"),
            Some(CommandEffect::OpenPalette)
        );
        assert_eq!(
            registry.dispatch("/rewind"),
            Some(CommandEffect::OpenRewind { prefill: true })
        );
        assert_eq!(
            registry.dispatch("/rewind --no-prefill"),
            Some(CommandEffect::OpenRewind { prefill: false })
        );
        assert_eq!(
            registry.dispatch("/rewind --bad"),
            Some(CommandEffect::SystemMessage(
                "unknown option for /rewind: --bad (usage: /rewind [--no-prefill])".into()
            ))
        );
        assert_eq!(registry.dispatch("/quit"), Some(CommandEffect::Quit));
        assert_eq!(registry.dispatch("/exit"), Some(CommandEffect::Quit));
        assert_eq!(registry.dispatch("/q"), Some(CommandEffect::Quit));
        assert_eq!(
            registry.dispatch("/clear"),
            Some(CommandEffect::ClearTranscript)
        );
        assert_eq!(
            registry.dispatch("/clear-screen"),
            Some(CommandEffect::ClearScreen(None))
        );
        assert_eq!(
            registry.dispatch("/clear-screen 3"),
            Some(CommandEffect::ClearScreen(Some(3)))
        );
        assert_eq!(
            registry.dispatch("/clear-screen nope"),
            Some(CommandEffect::SystemMessage(
                "invalid turn count for /clear-screen: nope".into()
            ))
        );
        assert_eq!(
            registry.dispatch("/nope"),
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
            registry.dispatch("/pick Choose"),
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
            registry.dispatch("/p Choose"),
            Some(CommandEffect::OpenOverlay(Overlay::select(
                "Choose",
                vec!["one".into(), "two".into()]
            )))
        );

        assert_eq!(registry.dispatch("/h"), Some(CommandEffect::ShowHelp));
        let help = registry.format_help_markdown(&Keymap::default());
        assert!(help.contains("`/help` (`/h`)"));
        assert!(help.contains("`/pick` (`/choose`, `/p`)"));

        assert_eq!(
            registry.dispatch("/dangling"),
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

        assert_eq!(registry.dispatch("/exit"), Some(CommandEffect::Quit));
        let help = registry.format_help_markdown(&Keymap::default());
        assert!(help.contains("`/review`"));
        assert!(help.contains("Review changes for correctness"));
        assert!(!help.contains("`/always-on`"));
        assert!(!help.contains("`/hidden`"));

        assert_eq!(
            registry.dispatch("/review"),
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
            registry.dispatch("/review focus on error handling"),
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
        let Some(CommandEffect::SystemMessage(err)) = registry.dispatch("/review") else {
            panic!("expected error system message");
        };
        assert!(err.contains("failed to load skill `review`"));
    }

    #[test]
    fn fork_slash_command_parses_optional_turn_index() {
        let registry = CommandRegistry::with_builtins();
        assert_eq!(registry.dispatch("/fork"), Some(CommandEffect::Fork(None)));
        assert_eq!(
            registry.dispatch("/fork 1"),
            Some(CommandEffect::Fork(Some(1)))
        );
        assert_eq!(
            registry.dispatch("/fork nope"),
            Some(CommandEffect::SystemMessage(
                "invalid turn index for /fork: nope".into()
            ))
        );
    }
}
