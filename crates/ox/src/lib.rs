//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod headless;
mod interactive;
mod logging;
mod mcp;
mod runtime;
mod sessions;
mod workspace;

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use ox_core::agent::DEFAULT_MAX_TURNS;
use ox_core::client::{ReasoningEffort, Request};
use ox_core::message::Message;
use ox_core::trust::TrustDecision;

use crate::headless::{run_complete, run_headless};
use crate::interactive::{run_acp, run_chat};
use crate::mcp::{resolve_socket_path, run_mcp_call, run_mcp_list};
use crate::runtime::{ProviderLookup, build_wire, resolve_provider};
use crate::sessions::{
    SessionMode, open_session_store, run_sessions_delete, run_sessions_list, run_sessions_show,
};
use crate::workspace::resolve_workspace_trust;

/// Terminal-based AI coding assistant.
#[derive(Debug, Parser)]
#[command(name = "ox", version, about)]
struct Cli {
    /// Optional subcommand (defaults to interactive chat TUI).
    #[command(subcommand)]
    command: Option<Command>,
    /// Interactive chat flags used when no subcommand is specified.
    #[command(flatten)]
    chat: ChatArgs,
}

/// Shared provider and model selection flags.
#[derive(Debug, Default, Args)]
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

impl ProviderArgs {
    pub(crate) fn to_lookup<'a>(&'a self, project_root: Option<&'a Path>) -> ProviderLookup<'a> {
        ProviderLookup {
            config_path: self.config.clone(),
            default_config_path: None,
            project_root,
            model_arg: self.model.as_deref(),
            profile_arg: self.profile.as_deref(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            reasoning_effort_arg: self.reasoning_effort,
        }
    }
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

/// Shared session persistence flags for interactive and headless runs.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct SessionArgs {
    /// Resume an existing session by identifier.
    #[arg(long, conflicts_with_all = ["continue_session", "no_session"])]
    pub(crate) session: Option<String>,
    /// Resume the most recently updated session.
    #[arg(long = "continue", conflicts_with_all = ["session", "no_session"])]
    pub(crate) continue_session: bool,
    /// Fork the resumed or most recent session into a new session before running.
    #[arg(long, conflicts_with = "no_session")]
    pub(crate) fork: bool,
    /// Run without reading or persisting session state.
    #[arg(long, conflicts_with_all = ["session", "continue_session", "fork"])]
    pub(crate) no_session: bool,
    /// Override the SQLite session database path.
    #[arg(long)]
    pub(crate) session_db: Option<PathBuf>,
}

impl SessionArgs {
    pub(crate) fn to_mode(&self) -> Option<SessionMode> {
        if self.no_session {
            None
        } else if self.fork {
            Some(match &self.session {
                Some(id) => SessionMode::Fork(id.clone()),
                None => SessionMode::ForkLatest,
            })
        } else if self.continue_session {
            Some(SessionMode::Continue)
        } else if let Some(id) = &self.session {
            Some(SessionMode::Resume(id.clone()))
        } else {
            Some(SessionMode::New)
        }
    }
}

/// Shared workspace flags for chat TUI, ACP server, and headless runs.
#[derive(Debug, Args)]
pub(crate) struct WorkspaceArgs {
    /// Provider and model flags.
    #[command(flatten)]
    pub(crate) provider: ProviderArgs,
    /// Working directory for built-in tools (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Maximum number of model turns per prompt.
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
    pub(crate) max_turns: usize,
    /// Trust the working directory (enables project-local skills, MCP configs, memory, models, and prompts).
    #[arg(long)]
    pub(crate) trust: bool,
}

/// Interactive chat TUI flags.
#[derive(Debug, Args)]
pub(crate) struct ChatArgs {
    /// Workspace, provider, and model flags.
    #[command(flatten)]
    pub(crate) workspace: WorkspaceArgs,
    /// Session persistence flags.
    #[command(flatten)]
    pub(crate) session: SessionArgs,
}

/// Headless agent execution flags.
#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Prompt text to send to the model.
    #[arg(short, long)]
    pub(crate) prompt: String,
    /// Workspace, provider, and model flags.
    #[command(flatten)]
    pub(crate) workspace: WorkspaceArgs,
    /// File path to attach to the user prompt (repeatable).
    #[arg(short = 'a', long = "attach", value_name = "PATH")]
    pub(crate) attach: Vec<PathBuf>,
    /// Session persistence flags.
    #[command(flatten)]
    pub(crate) session: SessionArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve Agent Client Protocol (ACP) clients over stdio.
    Acp(WorkspaceArgs),
    /// Launch the interactive terminal UI.
    Chat(ChatArgs),
    /// Send a single prompt to a configured provider and stream the response.
    Complete {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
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
}

#[derive(Debug, Subcommand)]
enum McpCommand {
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

/// Flags for `ox sessions show`.
#[derive(Debug, Args)]
pub(crate) struct SessionShowArgs {
    /// Identifier of the session to display.
    pub(crate) id: String,
    /// Show all raw messages across all compaction epochs.
    #[arg(long, conflicts_with = "epoch")]
    pub(crate) full: bool,
    /// Show raw messages from a specific 1-based compaction epoch.
    #[arg(long, value_name = "N", conflicts_with = "full")]
    pub(crate) epoch: Option<usize>,
    /// Filter displayed messages by a case-insensitive substring match.
    #[arg(long, value_name = "PATTERN")]
    pub(crate) grep: Option<String>,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List persisted sessions ordered by last update time.
    List,
    /// Show persisted messages for a session.
    Show(SessionShowArgs),
    /// Delete a persisted session and its messages.
    Delete {
        /// Identifier of the session to delete.
        id: String,
    },
}

/// Parses CLI arguments from the process environment and dispatches the selected command.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let log_mode = match cli.command {
        None | Some(Command::Chat(_)) => logging::LogMode::Tui,
        Some(
            Command::Acp(_)
            | Command::Complete { .. }
            | Command::Mcp { .. }
            | Command::Run(_)
            | Command::Sessions { .. },
        ) => logging::LogMode::Headless,
    };
    logging::init(log_mode);
    dispatch(cli).await
}

async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Acp(acp)) => run_acp(acp).await,
        Some(Command::Chat(chat)) => run_chat(chat).await,
        Some(Command::Complete { common }) => run_complete_command(common).await,
        Some(Command::Mcp { action, socket }) => run_mcp_command(action, socket).await,
        Some(Command::Run(args)) => run_headless(args).await,
        Some(Command::Sessions { action, session_db }) => {
            run_sessions_command(action, session_db, std::io::stdout())
        }
        None => run_chat(cli.chat).await,
    }
}

async fn run_complete_command(common: PromptArgs) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let project_root = cwd
        .as_deref()
        .filter(|dir| resolve_workspace_trust(dir, false, false) == TrustDecision::Allowed);
    let runtime = resolve_provider(common.provider.to_lookup(project_root)).await?;
    let wire = build_wire(runtime.model.provider)?;
    let req = Request {
        model: runtime.model.wire_model,
        system: common.provider.system,
        messages: vec![Message::user(common.prompt)],
        tools: Vec::new(),
        max_output_tokens: runtime.model.max_output_tokens,
        reasoning_effort: runtime.model.reasoning_effort,
    };
    run_complete(&*wire, req).await
}

async fn run_mcp_command(action: McpCommand, socket: Option<PathBuf>) -> Result<()> {
    let socket_path = resolve_socket_path(socket)?;
    match action {
        McpCommand::List { json } => run_mcp_list(&socket_path, json, std::io::stdout()).await,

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

fn run_sessions_command(
    action: SessionsCommand,
    session_db: Option<PathBuf>,
    stdout: impl std::io::Write,
) -> Result<()> {
    let store = open_session_store(session_db)?;
    match action {
        SessionsCommand::List => run_sessions_list(&store, stdout),
        SessionsCommand::Show(args) => run_sessions_show(&store, &args, stdout),
        SessionsCommand::Delete { id } => run_sessions_delete(&store, &id, stdout),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser as _;
    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::ReasoningEffort;
    use ox_core::session::SessionStore;
    use tempfile::TempDir;

    use super::{
        Cli, Command, RunArgs, SessionArgs, SessionShowArgs, SessionsCommand, run_sessions_command,
    };
    use crate::sessions::SessionMode;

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
    fn cli_acp_rejects_session_flags() {
        assert!(Cli::try_parse_from(["ox", "acp", "--fork"]).is_err());
        assert!(Cli::try_parse_from(["ox", "acp", "--session", "abc"]).is_err());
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
                assert_eq!(
                    chat.workspace.provider.model.as_deref(),
                    Some("gemini-4-hydrogen")
                );
                assert_eq!(chat.workspace.cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(chat.workspace.max_turns, 8);
            }

            other => panic!("expected Chat command, got {other:?}"),
        }
    }

    #[test]
    fn cli_defaults_to_interactive_chat_without_subcommand() {
        let cli = Cli::try_parse_from(["ox", "-m", "gpt-6.2"]).expect("parse default interactive");
        assert!(cli.command.is_none());
        assert_eq!(
            cli.chat.workspace.provider.model.as_deref(),
            Some("gpt-6.2")
        );
        assert_eq!(cli.chat.workspace.max_turns, DEFAULT_MAX_TURNS);
    }

    #[test]
    fn cli_parses_run_subcommand_with_all_flags() {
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
                prompt,
                workspace,
                attach,
                session,
            })) => {
                assert_eq!(prompt, "hello");
                assert_eq!(attach, Vec::<PathBuf>::new());
                assert_eq!(workspace.provider.model.as_deref(), Some("gemini"));
                assert_eq!(
                    workspace.provider.reasoning_effort,
                    Some(ReasoningEffort::High)
                );
                assert_eq!(workspace.cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(workspace.max_turns, 5);
                assert_eq!(session.session.as_deref(), Some("session-123"));
                assert!(!session.continue_session);
                assert!(!session.fork);
                assert!(!session.no_session);
                assert_eq!(session.session_db, Some(PathBuf::from("/tmp/test.db")));
                assert_eq!(
                    session.to_mode(),
                    Some(SessionMode::Resume("session-123".into()))
                );
                assert!(!workspace.trust);
            }

            other => panic!("expected Run command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_run_subcommand_defaults() {
        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi"]).expect("parse default ox run");
        assert!(matches!(
            cli.command,
            Some(Command::Run(RunArgs {
                workspace: super::WorkspaceArgs {
                    max_turns: DEFAULT_MAX_TURNS,
                    cwd: None,
                    ..
                },
                session: SessionArgs {
                    session: None,
                    continue_session: false,
                    fork: false,
                    no_session: false,
                    session_db: None,
                },
                ..
            }))
        ));
    }

    #[test]
    fn cli_parses_run_continue_and_no_session_flags() {
        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--continue"])
            .expect("parse ox run --continue");
        assert!(matches!(cli.command, Some(Command::Run(r)) if r.session.continue_session));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--no-session"])
            .expect("parse ox run --no-session");
        assert!(matches!(cli.command, Some(Command::Run(r)) if r.session.no_session));
    }

    #[test]
    fn cli_run_rejects_conflicting_session_flags() {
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
    }

    #[test]
    fn cli_parses_complete_subcommand() {
        let cli = Cli::try_parse_from(["ox", "complete", "-p", "hi"]).expect("parse ox complete");
        assert!(matches!(cli.command, Some(Command::Complete { .. })));
    }

    #[test]
    fn cli_parses_repeatable_run_attach_flags() {
        let cli = Cli::try_parse_from([
            "ox",
            "run",
            "-p",
            "describe these",
            "-a",
            "diagram.png",
            "--attach",
            "notes.pdf",
        ])
        .expect("parse ox run with attachments");
        let Some(Command::Run(run)) = cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(
            run.attach,
            vec![PathBuf::from("diagram.png"), PathBuf::from("notes.pdf")]
        );
    }

    #[test]
    fn cli_parses_fork_session_flags() {
        let cli =
            Cli::try_parse_from(["ox", "run", "-p", "hi", "--fork"]).expect("parse ox run --fork");
        let Some(Command::Run(run)) = cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(run.session.to_mode(), Some(SessionMode::ForkLatest));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--session", "s1", "--fork"])
            .expect("parse ox run --session s1 --fork");
        let Some(Command::Run(run)) = cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(run.session.to_mode(), Some(SessionMode::Fork("s1".into())));

        let cli = Cli::try_parse_from(["ox", "--fork", "--session-db", "/tmp/ox.db"])
            .expect("parse interactive ox --fork");
        assert!(cli.command.is_none());
        assert_eq!(cli.chat.session.to_mode(), Some(SessionMode::ForkLatest));
    }

    #[test]
    fn cli_run_rejects_fork_with_no_session() {
        assert!(
            Cli::try_parse_from(["ox", "run", "-p", "hi", "--fork", "--no-session"]).is_err(),
            "--fork and --no-session must conflict"
        );
    }

    #[test]
    fn resolve_session_mode_selects_expected_variant() {
        assert_eq!(
            SessionArgs {
                no_session: true,
                ..Default::default()
            }
            .to_mode(),
            None
        );
        assert_eq!(
            SessionArgs {
                continue_session: true,
                ..Default::default()
            }
            .to_mode(),
            Some(SessionMode::Continue)
        );
        assert_eq!(
            SessionArgs {
                session: Some("s1".into()),
                ..Default::default()
            }
            .to_mode(),
            Some(SessionMode::Resume("s1".into()))
        );
        assert_eq!(
            SessionArgs {
                fork: true,
                ..Default::default()
            }
            .to_mode(),
            Some(SessionMode::ForkLatest)
        );
        assert_eq!(
            SessionArgs {
                session: Some("s1".into()),
                fork: true,
                ..Default::default()
            }
            .to_mode(),
            Some(SessionMode::Fork("s1".into()))
        );
        assert_eq!(SessionArgs::default().to_mode(), Some(SessionMode::New));
    }

    #[test]
    fn cli_parses_sessions_list_subcommand() {
        let cli = Cli::try_parse_from(["ox", "sessions", "list", "--session-db", "/tmp/ox.db"])
            .expect("parse ox sessions list");
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::List,
                session_db: Some(ref path),
            }) if path == &PathBuf::from("/tmp/ox.db")
        ));
    }

    #[test]
    fn cli_parses_sessions_show_full_and_grep() {
        let cli = Cli::try_parse_from([
            "ox",
            "sessions",
            "show",
            "session-42",
            "--full",
            "--grep",
            "needle",
        ])
        .expect("parse ox sessions show --full");
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::Show(SessionShowArgs {
                    ref id,
                    full: true,
                    epoch: None,
                    grep: Some(ref pattern),
                }),
                session_db: None,
            }) if id == "session-42" && pattern == "needle"
        ));
    }

    #[test]
    fn cli_parses_sessions_show_epoch() {
        let cli = Cli::try_parse_from(["ox", "sessions", "show", "session-42", "--epoch", "2"])
            .expect("parse ox sessions show --epoch");
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::Show(SessionShowArgs {
                    ref id,
                    full: false,
                    epoch: Some(2),
                    grep: None,
                }),
                session_db: None,
            }) if id == "session-42"
        ));
    }

    #[test]
    fn cli_sessions_show_rejects_full_with_epoch() {
        assert!(
            Cli::try_parse_from([
                "ox",
                "sessions",
                "show",
                "session-42",
                "--full",
                "--epoch",
                "1"
            ])
            .is_err(),
            "--full and --epoch must conflict"
        );
    }

    #[test]
    fn cli_parses_sessions_delete_subcommand() {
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
