//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod headless;
mod interactive;
mod mcp;
mod runtime;
mod sessions;
mod workspace;

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::{Args, Parser, Subcommand};

use ox_core::agent::DEFAULT_MAX_TURNS;
use ox_core::client::ReasoningEffort;
use ox_core::session::SessionStore;
use ox_core::trust::TrustDecision;

use crate::headless::{run_complete, run_headless};
use crate::interactive::{run_acp, run_chat};
use crate::mcp::{resolve_socket_path, run_mcp_call, run_mcp_list};
use crate::runtime::{ProviderLookup, build_wire, resolve_provider, resolve_reasoning_effort};
use crate::sessions::{resolve_session_db_path, run_sessions_delete, run_sessions_list};
use crate::workspace::resolve_workspace_trust;

/// Terminal-based AI coding assistant.
#[derive(Debug, Parser)]
#[command(name = "ox", version, about)]
pub(crate) struct Cli {
    /// Optional subcommand (defaults to interactive chat TUI).
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
    /// Interactive chat flags used when no subcommand is specified.
    #[command(flatten)]
    pub(crate) chat: ChatArgs,
}

/// Shared provider and model selection flags.
#[derive(Debug, Args)]
pub(crate) struct ProviderArgs {
    /// Path to a TOML configuration file.
    #[arg(short, long, env = "OX_CONFIG")]
    pub(crate) config: Option<PathBuf>,
    /// Model name or key in the configuration file.
    #[arg(short, long)]
    pub(crate) model: Option<String>,
    /// Named profile from `[profiles]` in the configuration file.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Optional system instruction.
    #[arg(short, long)]
    pub(crate) system: Option<String>,
    /// Optional base URL override for the provider.
    #[arg(long)]
    pub(crate) base_url: Option<String>,
    /// Optional API key fallback used when no credential is set in the config file.
    #[arg(long)]
    pub(crate) api_key: Option<String>,
    /// Optional reasoning effort level (off, minimal, low, medium, high, xhigh, max).
    #[arg(long)]
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
}

/// Shared prompt and provider selection flags.
#[derive(Debug, Args)]
pub(crate) struct PromptArgs {
    /// Prompt text to send to the model.
    #[arg(short, long)]
    pub(crate) prompt: String,
    /// Provider and model flags.
    #[command(flatten)]
    pub(crate) provider: ProviderArgs,
}

/// Interactive chat TUI flags.
#[derive(Debug, Args)]
pub(crate) struct ChatArgs {
    /// Provider and model flags.
    #[command(flatten)]
    pub(crate) provider: ProviderArgs,
    /// Working directory for built-in tools (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Maximum number of model turns per prompt.
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
    pub(crate) max_turns: usize,
    /// Trust the working directory (enables project-local skills, memory, models, and prompts).
    #[arg(long)]
    pub(crate) trust: bool,
}

/// Headless agent execution flags.
#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Prompt and provider flags.
    #[command(flatten)]
    pub(crate) common: PromptArgs,
    /// Working directory for built-in tools (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Maximum number of model turns.
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
    pub(crate) max_turns: usize,
    /// Resume an existing session by identifier.
    #[arg(long, conflicts_with_all = ["continue_session", "no_session"])]
    pub(crate) session: Option<String>,
    /// Resume the most recently updated session.
    #[arg(long = "continue", conflicts_with_all = ["session", "no_session"])]
    pub(crate) continue_session: bool,
    /// Run without reading or persisting session state.
    #[arg(long, conflicts_with_all = ["session", "continue_session"])]
    pub(crate) no_session: bool,
    /// Override the SQLite session database path.
    #[arg(long)]
    pub(crate) session_db: Option<PathBuf>,
    /// Trust the working directory (enables project-local skills, memory, models, and prompts).
    #[arg(long)]
    pub(crate) trust: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Serve Agent Client Protocol (ACP) clients over stdio.
    Acp(ChatArgs),
    /// Launch the interactive terminal UI.
    Chat(ChatArgs),
    /// Send a single prompt to a configured provider and stream the response.
    Complete {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
    },
    /// Run the multi-turn agent with built-in tools and stream output.
    Run(RunArgs),
    /// Manage persisted conversation sessions.
    Sessions {
        /// Session management action.
        #[command(subcommand)]
        action: SessionsCommand,
        /// Override the SQLite session database path.
        #[arg(long, global = true)]
        session_db: Option<PathBuf>,
    },
    /// Call and inspect MCP tools over a local Unix socket.
    Mcp {
        /// MCP subcommand action.
        #[command(subcommand)]
        action: McpCommand,
        /// Path to the `ox-plugin-mcp` Unix domain socket.
        #[arg(long, env = "OX_MCP_SOCK", global = true, value_name = "PATH")]
        socket: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum McpCommand {
    /// List available MCP tools.
    List {
        /// Emit raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Call an MCP tool with JSON arguments from the command line or stdin.
    Call {
        /// Qualified tool name (`<server>__<tool>`).
        tool: String,
        /// JSON arguments object (reads from stdin when omitted or `-`).
        arguments: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SessionsCommand {
    /// List persisted sessions ordered by last update time.
    List,
    /// Delete a persisted session and its messages.
    Delete {
        /// Identifier of the session to delete.
        id: String,
    },
}

/// Parses CLI arguments from the process environment and dispatches the selected command.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    dispatch(cli).await
}

async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Acp(acp)) => run_acp(acp).await,

        Some(Command::Chat(chat)) => run_chat(chat).await,

        Some(Command::Complete { common }) => {
            let cwd = std::env::current_dir().ok();
            let project_root = cwd
                .as_deref()
                .filter(|dir| resolve_workspace_trust(dir, false, false) == TrustDecision::Allowed);
            let runtime = resolve_provider(ProviderLookup {
                config_path: common.provider.config,
                default_config_path: None,
                project_root,
                model_arg: common.provider.model.as_deref(),
                profile_arg: common.provider.profile.as_deref(),
                base_url: common.provider.base_url,
                api_key: common.provider.api_key,
            })
            .await?;
            let reasoning_effort = resolve_reasoning_effort(
                project_root,
                &runtime.wire_model,
                common.provider.reasoning_effort,
                runtime.reasoning_effort,
            )?;
            let wire = build_wire(runtime.provider)?;
            run_complete(
                &*wire,
                runtime.wire_model,
                common.provider.system,
                common.prompt,
                runtime.max_output_tokens,
                reasoning_effort,
            )
            .await
        }

        Some(Command::Run(args)) => run_headless(args).await,

        Some(Command::Sessions { action, session_db }) => {
            run_sessions_command(action, session_db, std::io::stdout())
        }

        Some(Command::Mcp { action, socket }) => {
            let socket_path = resolve_socket_path(socket)?;
            match action {
                McpCommand::List { json } => {
                    run_mcp_list(&socket_path, json, std::io::stdout()).await
                }

                McpCommand::Call { tool, arguments } => {
                    run_mcp_call(
                        &socket_path,
                        &tool,
                        arguments.as_deref(),
                        std::io::stdin(),
                        std::io::stdout(),
                    )
                    .await
                }
            }
        }

        None => run_chat(cli.chat).await,
    }
}

fn run_sessions_command(
    action: SessionsCommand,
    session_db: Option<PathBuf>,
    stdout: impl std::io::Write,
) -> Result<()> {
    let db_path = resolve_session_db_path(session_db)?;
    let store = SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))?;
    match action {
        SessionsCommand::List => run_sessions_list(&store, stdout),
        SessionsCommand::Delete { id } => run_sessions_delete(&store, &id, stdout),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser as _;
    use tempfile::TempDir;

    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::ReasoningEffort;
    use ox_core::session::SessionStore;

    use super::{Cli, Command, RunArgs, SessionsCommand, run_sessions_command};

    #[test]
    fn cli_parses_acp_subcommand() {
        let cli = Cli::try_parse_from([
            "ox",
            "acp",
            "-m",
            "gemini-4-neon",
            "-C",
            "/tmp",
            "--max-turns",
            "8",
        ])
        .expect("parse ox acp");
        match cli.command {
            Some(Command::Acp(acp)) => {
                assert_eq!(acp.provider.model.as_deref(), Some("gemini-4-neon"));
                assert_eq!(acp.cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(acp.max_turns, 8);
            }

            other => panic!("expected Acp command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_chat_subcommand() {
        let cli = Cli::try_parse_from([
            "ox",
            "chat",
            "-m",
            "gemini-4-hydrogen",
            "-C",
            "/tmp",
            "--max-turns",
            "8",
        ])
        .expect("parse ox chat");
        match cli.command {
            Some(Command::Chat(chat)) => {
                assert_eq!(chat.provider.model.as_deref(), Some("gemini-4-hydrogen"));
                assert_eq!(chat.cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(chat.max_turns, 8);
            }

            other => panic!("expected Chat command, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["ox", "-m", "gpt-6.2"]).expect("parse default interactive");
        assert!(cli.command.is_none());
        assert_eq!(cli.chat.provider.model.as_deref(), Some("gpt-6.2"));
        assert_eq!(cli.chat.max_turns, DEFAULT_MAX_TURNS);
    }

    #[test]
    fn cli_parses_run_and_complete_subcommands() {
        let cli = Cli::try_parse_from([
            "ox",
            "run",
            "-p",
            "hello",
            "-m",
            "gemini",
            "-C",
            "/tmp",
            "--max-turns",
            "5",
            "--reasoning-effort",
            "high",
            "--session",
            "session-123",
            "--session-db",
            "/tmp/test.db",
        ])
        .expect("parse ox run");

        match cli.command {
            Some(Command::Run(RunArgs {
                common,
                cwd,
                max_turns,
                session,
                continue_session,
                no_session,
                session_db,
                trust,
            })) => {
                assert_eq!(common.prompt, "hello");
                assert_eq!(common.provider.model.as_deref(), Some("gemini"));
                assert_eq!(
                    common.provider.reasoning_effort,
                    Some(ReasoningEffort::High)
                );
                assert_eq!(cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(max_turns, 5);
                assert_eq!(session.as_deref(), Some("session-123"));
                assert!(!continue_session);
                assert!(!no_session);
                assert_eq!(session_db, Some(PathBuf::from("/tmp/test.db")));
                assert!(!trust);
            }

            other => panic!("expected Run command, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi"]).expect("parse default ox run");
        assert!(matches!(
            cli.command,
            Some(Command::Run(RunArgs {
                max_turns: DEFAULT_MAX_TURNS,
                cwd: None,
                session: None,
                continue_session: false,
                no_session: false,
                session_db: None,
                ..
            }))
        ));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--continue"])
            .expect("parse ox run --continue");
        assert!(matches!(
            cli.command,
            Some(Command::Run(RunArgs {
                continue_session: true,
                ..
            }))
        ));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--no-session"])
            .expect("parse ox run --no-session");
        assert!(matches!(
            cli.command,
            Some(Command::Run(RunArgs {
                no_session: true,
                ..
            }))
        ));

        assert!(
            Cli::try_parse_from(["ox", "run", "-p", "hi", "--session", "s1", "--continue"])
                .is_err(),
            "--session and --continue must conflict"
        );
        assert!(
            Cli::try_parse_from(["ox", "run", "-p", "hi", "--continue", "--no-session"]).is_err(),
            "--continue and --no-session must conflict"
        );
        assert!(
            Cli::try_parse_from(["ox", "run", "-p", "hi", "--session", "s1", "--no-session"])
                .is_err(),
            "--session and --no-session must conflict"
        );

        let cli = Cli::try_parse_from(["ox", "complete", "-p", "hi"]).expect("parse ox complete");
        assert!(matches!(cli.command, Some(Command::Complete { .. })));
    }

    #[test]
    fn cli_parses_sessions_subcommands() {
        let cli = Cli::try_parse_from(["ox", "sessions", "list", "--session-db", "/tmp/ox.db"])
            .expect("parse ox sessions list");
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::List,
                session_db: Some(ref path),
            }) if path == &PathBuf::from("/tmp/ox.db")
        ));

        let cli = Cli::try_parse_from(["ox", "sessions", "delete", "session-42"])
            .expect("parse ox sessions delete");
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::Delete { ref id },
                session_db: None,
            }) if id == "session-42"
        ));
    }

    #[test]
    fn run_sessions_command_lists_and_deletes_from_db_path() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open store");
        store
            .create_session("session-99", "CLI test", "gpt-6.2", "/tmp")
            .expect("create session");
        drop(store);

        let mut stdout = Vec::new();
        run_sessions_command(SessionsCommand::List, Some(db_path.clone()), &mut stdout)
            .expect("list sessions");
        let listed = String::from_utf8(stdout).expect("utf8");
        assert!(listed.contains("session-99"));
        assert!(listed.contains("gpt-6.2"));

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Delete {
                id: "session-99".into(),
            },
            Some(db_path),
            &mut stdout,
        )
        .expect("delete session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Deleted session session-99\n"
        );
    }
}
