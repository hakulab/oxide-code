//! Pluggable slash command registry shared by built-in and extension commands.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::overlay::Overlay;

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
    /// Append a system message to the transcript.
    SystemMessage(String),
    /// Open an inline [`Overlay`] primitive.
    OpenOverlay(Overlay),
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
}

impl CommandRegistry {
    /// Creates a registry pre-populated with built-in slash commands.
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        registry.register("clear", "Clear transcript and conversation history", |_| {
            CommandEffect::ClearTranscript
        });
        registry.register(
            "help",
            "Show available slash commands and keybindings",
            |_| CommandEffect::SystemMessage(String::new()),
        );
        registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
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

        if name == "help" {
            return Some(CommandEffect::SystemMessage(self.format_help()));
        }

        if let Some(cmd) = self.commands.get(name) {
            Some((cmd.handler)(args))
        } else {
            Some(CommandEffect::SystemMessage(format!(
                "unknown command: /{name} (try /help)"
            )))
        }
    }

    fn format_help(&self) -> String {
        let mut lines = vec!["Commands:".to_owned()];
        for cmd in self.commands.values() {
            lines.push(format!("  /{:<8} {}", cmd.spec.name, cmd.spec.description));
        }
        lines.push(
            "Keybindings: Ctrl+O toggle tool output, Esc dismiss overlay, Ctrl+C quit".to_owned(),
        );
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use crate::overlay::Overlay;

    use super::{CommandEffect, CommandRegistry};

    #[test]
    fn with_builtins_dispatches_help_clear_quit_and_unknown() {
        let registry = CommandRegistry::with_builtins();

        assert_eq!(registry.dispatch("hello"), None);
        assert_eq!(registry.dispatch("/quit"), Some(CommandEffect::Quit));
        assert_eq!(
            registry.dispatch("/clear"),
            Some(CommandEffect::ClearTranscript)
        );

        let Some(CommandEffect::SystemMessage(help)) = registry.dispatch("/help") else {
            panic!("expected help system message");
        };
        assert!(help.contains("/clear"));
        assert!(help.contains("/help"));
        assert!(help.contains("/quit"));
        assert!(help.contains("Ctrl+O"));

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
}
