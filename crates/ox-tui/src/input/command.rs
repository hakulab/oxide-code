//! Pluggable slash command registry shared by built-in and extension commands.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use ox_core::skills::SkillRegistry;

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
    /// Append a system message to the transcript.
    SystemMessage(String),
    /// Open an inline [`Overlay`] primitive.
    OpenOverlay(Overlay),
    /// Submit a prompt to the agent (for example, from a user-invocable skill slash command).
    SubmitPrompt(String),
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
            "help",
            "Show available slash commands and keybindings",
            |_| CommandEffect::SystemMessage(String::new()),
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
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix('/')?;
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(cmd, tail)| (cmd, tail.trim()));
        let canonical = self.aliases.get(name).map_or(name, String::as_str);

        if canonical == "help" {
            return Some(CommandEffect::SystemMessage(self.format_help()));
        }

        if let Some(cmd) = self.commands.get(canonical) {
            Some((cmd.handler)(args))
        } else {
            Some(CommandEffect::SystemMessage(format!(
                "unknown command: /{name} (try /help)"
            )))
        }
    }

    fn format_help(&self) -> String {
        const KEYBINDINGS: &[(&str, &str)] = &[
            ("Left / Right", "Move cursor left / right"),
            (
                "Alt+Left / Right, Ctrl+Left / Right",
                "Move cursor one word left / right",
            ),
            (
                "Home / End, Super+Left / Right, Ctrl+A / E",
                "Move cursor to start / end of line",
            ),
            (
                "Ctrl+Home / End, Super+Up / Down",
                "Move cursor to start / end of buffer",
            ),
            ("Backspace / Delete", "Delete character before / at cursor"),
            ("Alt / Ctrl+Backspace, Ctrl+W", "Kill word left"),
            ("Alt / Ctrl+Delete", "Kill word right"),
            (
                "Super+Backspace, Ctrl+U / Ctrl+K",
                "Kill to start / end of line",
            ),
            ("Ctrl+Y", "Yank killed text"),
            ("Ctrl+P / Ctrl+N", "Previous / next prompt in history"),
            ("Ctrl+R", "Reverse search prompt history"),
            ("Enter", "Submit prompt or slash command"),
            ("Shift+Enter / Alt+Enter / Ctrl+J", "Insert newline"),
            ("Up / Down", "Scroll transcript up / down"),
            ("PageUp / PageDown", "Scroll transcript by page"),
            ("Ctrl+G", "Edit prompt in $VISUAL / $EDITOR"),
            ("Ctrl+L", "Clear screen (keep recent turns)"),
            ("Ctrl+O", "Toggle tool output"),
            ("Esc", "Dismiss overlay"),
            ("Ctrl+C", "Quit"),
            ("Ctrl+D", "Delete char or quit when empty"),
        ];

        let rows: Vec<(String, &str)> = self
            .commands
            .values()
            .map(|cmd| {
                let aliases = self.aliases_for(&cmd.spec.name);
                let label = if aliases.is_empty() {
                    format!("/{}", cmd.spec.name)
                } else {
                    let formatted = aliases
                        .into_iter()
                        .map(|alias| format!("/{alias}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("/{} ({formatted})", cmd.spec.name)
                };
                (label, cmd.spec.description.as_str())
            })
            .collect();
        let width = rows
            .iter()
            .map(|(label, _)| label.len())
            .chain(KEYBINDINGS.iter().map(|(label, _)| label.len()))
            .max()
            .unwrap_or(0)
            .max(8);

        let mut lines = vec!["Commands:".to_owned()];
        for (label, description) in rows {
            lines.push(format!("  {label:<width$}  {description}"));
        }
        lines.push(String::new());
        lines.push("Keybindings:".to_owned());
        for (label, description) in KEYBINDINGS {
            lines.push(format!("  {label:<width$}  {description}"));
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
    use crate::input::overlay::Overlay;

    use super::{CommandEffect, CommandRegistry};

    #[test]
    fn with_builtins_dispatches_help_clear_quit_aliases_and_unknown() {
        let registry = CommandRegistry::with_builtins();

        assert_eq!(registry.dispatch("hello"), None);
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

        let Some(CommandEffect::SystemMessage(help)) = registry.dispatch("/help") else {
            panic!("expected help system message");
        };
        assert_eq!(
            help,
            indoc::indoc! {"
                Commands:
                  /clear                                      Clear transcript and conversation history
                  /clear-screen                               Redraw screen and hide earlier turns (keeps history)
                  /help                                       Show available slash commands and keybindings
                  /quit (/exit, /q)                           Exit the TUI

                Keybindings:
                  Left / Right                                Move cursor left / right
                  Alt+Left / Right, Ctrl+Left / Right         Move cursor one word left / right
                  Home / End, Super+Left / Right, Ctrl+A / E  Move cursor to start / end of line
                  Ctrl+Home / End, Super+Up / Down            Move cursor to start / end of buffer
                  Backspace / Delete                          Delete character before / at cursor
                  Alt / Ctrl+Backspace, Ctrl+W                Kill word left
                  Alt / Ctrl+Delete                           Kill word right
                  Super+Backspace, Ctrl+U / Ctrl+K            Kill to start / end of line
                  Ctrl+Y                                      Yank killed text
                  Ctrl+P / Ctrl+N                             Previous / next prompt in history
                  Ctrl+R                                      Reverse search prompt history
                  Enter                                       Submit prompt or slash command
                  Shift+Enter / Alt+Enter / Ctrl+J            Insert newline
                  Up / Down                                   Scroll transcript up / down
                  PageUp / PageDown                           Scroll transcript by page
                  Ctrl+G                                      Edit prompt in $VISUAL / $EDITOR
                  Ctrl+L                                      Clear screen (keep recent turns)
                  Ctrl+O                                      Toggle tool output
                  Esc                                         Dismiss overlay
                  Ctrl+C                                      Quit
                  Ctrl+D                                      Delete char or quit when empty
            "}
            .trim_end()
        );

        assert_eq!(
            registry.dispatch("/nope"),
            Some(CommandEffect::SystemMessage(
                "unknown command: /nope (try /help)".into()
            ))
        );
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

        let Some(CommandEffect::SystemMessage(help)) = registry.dispatch("/h") else {
            panic!("expected help system message");
        };
        assert!(help.contains("/help (/h)"));
        assert!(help.contains("/pick (/choose, /p)"));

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
        let Some(CommandEffect::SystemMessage(help)) = registry.dispatch("/help") else {
            panic!("expected help system message");
        };
        assert!(help.contains("/review"));
        assert!(help.contains("Review changes for correctness"));
        assert!(!help.contains("/always-on"));
        assert!(!help.contains("/hidden"));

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
}
