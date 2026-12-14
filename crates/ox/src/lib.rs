//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod doctor;
mod headless;
mod interactive;
mod logging;
mod mcp;
mod permissions;
mod plugin_test;
mod runtime;
mod sessions;
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    pub(crate) fn mock_plugin_script() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh")
    }

    pub(crate) fn mock_plugin_command(mode: &str, args: &[&Path]) -> Vec<String> {
        let mut command = vec![
            "sh".to_owned(),
            mock_plugin_script().to_string_lossy().into_owned(),
            mode.to_owned(),
        ];
        command.extend(args.iter().map(|path| path.to_string_lossy().into_owned()));
        command
    }
}
mod workspace;

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{ArgGroup, Args, Parser, Subcommand};
use ox_core::client::{ReasoningEffort, Request};
use ox_core::message::Message;
use ox_core::permissions::{AllowlistFilter, PermissionScope};
use ox_core::trust::TrustDecision;

use crate::doctor::{DoctorArgs, run_doctor};
use crate::headless::{run_complete, run_headless};
use crate::interactive::{run_acp, run_chat};
use crate::mcp::{resolve_socket_path, run_mcp_call, run_mcp_list};
use crate::permissions::{open_state_store, run_permissions_clear, run_permissions_list};
use crate::plugin_test::{PluginTestArgs, run_plugin_test};
use crate::runtime::{ProviderLookup, build_wire, resolve_default_config_path, resolve_provider};
use crate::sessions::{
    SessionMode, open_session_store, run_sessions_delete, run_sessions_list, run_sessions_live,
    run_sessions_show,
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
    /// Named agent profile from configuration or `profiles/`.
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
    /// Optional reasoning effort level (off, low, medium, high, xhigh, max).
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
    /// Working directory for tools and workspace resources (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Maximum number of model turns per prompt.
    #[arg(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub(crate) max_turns: Option<usize>,
    /// Trust the working directory (enables project-local AGENTS.md, skills, profiles, MCP
    /// configs, models, and prompts).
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
    /// Run offline read-only diagnostics and display recent hook execution traces.
    Doctor(DoctorArgs),
    /// Call and inspect MCP tools over a local Unix socket.
    Mcp {
        /// MCP subcommand action.
        #[command(subcommand)]
        action: McpCommand,
        /// Path to the `ox-plugin-mcp` Unix domain socket.
        #[arg(long, env = "OX_MCP_SOCK", global = true, value_name = "PATH")]
        socket: Option<PathBuf>,
    },
    /// Inspect and clear persisted tool permission allowlist rules.
    Permissions {
        /// Permission allowlist action.
        #[command(subcommand)]
        action: PermissionsCommand,
        /// Override the SQLite state database path.
        #[arg(long, global = true)]
        state_db: Option<PathBuf>,
    },
    /// Inspect and validate out-of-process plugins.
    Plugin {
        /// Plugin subcommand action.
        #[command(subcommand)]
        action: PluginCommand,
    },
    /// Run the multi-turn agent loop and stream output.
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
    /// List currently running `ox` sessions registered for peer messaging.
    Live {
        /// Emit raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show persisted messages for a session.
    Show(SessionShowArgs),
    /// Delete a persisted session and its messages.
    Delete {
        /// Identifier of the session to delete.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum PluginCommand {
    /// Run protocol conformance checks against a plugin executable or configured plugin name.
    Test(PluginTestArgs),
}

#[derive(Debug, Subcommand)]
enum PermissionsCommand {
    /// List persisted tool permission allowlist rules.
    List {
        /// Filter to a specific session identifier.
        #[arg(long, conflicts_with = "project")]
        session: Option<String>,
        /// Filter to a specific project directory path.
        #[arg(long, conflicts_with = "session")]
        project: Option<PathBuf>,
        /// Filter to a specific tool name.
        #[arg(long)]
        tool: Option<String>,
        /// Emit raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Clear persisted tool permission allowlist rules.
    #[command(group(ArgGroup::new("scope").required(true)))]
    Clear {
        /// Clear rules for a specific session identifier.
        #[arg(long, group = "scope")]
        session: Option<String>,
        /// Clear rules for a specific project directory path.
        #[arg(long, group = "scope")]
        project: Option<PathBuf>,
        /// Clear all persisted allowlist rules across all scopes.
        #[arg(long, group = "scope")]
        all: bool,
        /// Restrict clearing to a specific tool name.
        #[arg(long)]
        tool: Option<String>,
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
            | Command::Doctor(_)
            | Command::Mcp { .. }
            | Command::Permissions { .. }
            | Command::Plugin { .. }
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
        Some(Command::Doctor(args)) => run_doctor(args, std::io::stdout()).await,
        Some(Command::Mcp { action, socket }) => run_mcp_command(action, socket).await,
        Some(Command::Permissions { action, state_db }) => {
            run_permissions_command(action, state_db, std::io::stdout())
        }
        Some(Command::Plugin { action }) => match action {
            PluginCommand::Test(args) => run_plugin_test(args, std::io::stdout()).await,
        },
        Some(Command::Run(args)) => run_headless(args).await,
        Some(Command::Sessions { action, session_db }) => {
            run_sessions_command(action, session_db, std::io::stdout()).await
        }
        None => run_chat(cli.chat).await,
    }
}

async fn run_complete_command(common: PromptArgs) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let project_root = cwd
        .as_deref()
        .filter(|dir| resolve_workspace_trust(dir, false, false) == TrustDecision::Allowed);
    let mut lookup = common.provider.to_lookup(project_root);
    lookup.default_config_path = resolve_default_config_path();
    let runtime = resolve_provider(lookup).await?;
    let wire = build_wire(runtime.model.provider)?;
    let system = common.provider.system.or_else(|| {
        runtime
            .active_profile
            .as_ref()
            .and_then(|profile| profile.system_prompt.clone())
    });
    let req = Request {
        model: runtime.model.wire_model,
        system,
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

async fn run_sessions_command(
    action: SessionsCommand,
    session_db: Option<PathBuf>,
    stdout: impl std::io::Write,
) -> Result<()> {
    if let SessionsCommand::Live { json } = action {
        return run_sessions_live(json, stdout).await;
    }
    let store = open_session_store(session_db)?;
    match action {
        SessionsCommand::List => run_sessions_list(&store, stdout),
        SessionsCommand::Live { .. } => unreachable!(),
        SessionsCommand::Show(args) => run_sessions_show(&store, &args, stdout),
        SessionsCommand::Delete { id } => run_sessions_delete(&store, &id, stdout),
    }
}

fn run_permissions_command(
    action: PermissionsCommand,
    state_db: Option<PathBuf>,
    stdout: impl std::io::Write,
) -> Result<()> {
    let store = open_state_store(state_db)?;
    match action {
        PermissionsCommand::List {
            session,
            project,
            tool,
            json,
        } => {
            let filter = build_allowlist_filter(session, project, tool);
            run_permissions_list(&store, &filter, json, stdout)
        }

        PermissionsCommand::Clear {
            session,
            project,
            all: _,
            tool,
        } => {
            let filter = build_allowlist_filter(session, project, tool);
            run_permissions_clear(&store, &filter, stdout)
        }
    }
}

fn build_allowlist_filter(
    session: Option<String>,
    project: Option<PathBuf>,
    tool: Option<String>,
) -> AllowlistFilter {
    let scope = if let Some(id) = session {
        Some(PermissionScope::Session(id))
    } else {
        project.map(PermissionScope::project)
    };
    AllowlistFilter {
        scope,
        tool_name: tool,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::{CommandFactory as _, Parser as _};
    use ox_core::client::ReasoningEffort;
    use ox_core::session::SessionStore;
    use ox_core::test_support::TEST_MODEL;
    use tempfile::TempDir;

    use super::{
        Cli, Command, McpCommand, PermissionsCommand, PluginCommand, RunArgs, SessionArgs,
        SessionShowArgs, SessionsCommand, run_sessions_command,
    };
    use crate::sessions::SessionMode;

    #[test]
    fn cli_command_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn cli_defaults_to_interactive_chat_without_subcommand() {
        let cli = Cli::try_parse_from(["ox", "-m", TEST_MODEL]).expect("parse default interactive");
        assert!(cli.command.is_none());
        assert_eq!(
            cli.chat.workspace.provider.model.as_deref(),
            Some(TEST_MODEL)
        );
        assert_eq!(cli.chat.workspace.max_turns, None);
    }

    #[test]
    fn cli_parses_run_subcommand_defaults_flags_and_attachments() {
        let default_cli =
            Cli::try_parse_from(["ox", "run", "-p", "hi"]).expect("parse default ox run");
        assert!(matches!(
            default_cli.command,
            Some(Command::Run(RunArgs {
                workspace: super::WorkspaceArgs {
                    max_turns: None,
                    cwd: None,
                    trust: false,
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

        let full_cli = Cli::try_parse_from([
            "ox",
            "run",
            "-p",
            "hello",
            "-m",
            TEST_MODEL,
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
            "-a",
            "diagram.png",
            "--attach",
            "notes.pdf",
        ])
        .expect("parse ox run with all flags");

        let Some(Command::Run(run)) = full_cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(run.prompt, "hello");
        assert_eq!(
            run.attach,
            vec![PathBuf::from("diagram.png"), PathBuf::from("notes.pdf")]
        );
        assert_eq!(run.workspace.provider.model.as_deref(), Some(TEST_MODEL));
        assert_eq!(
            run.workspace.provider.reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(run.workspace.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(run.workspace.max_turns, Some(5));
        assert_eq!(run.session.session.as_deref(), Some("session-123"));
        assert_eq!(run.session.session_db, Some(PathBuf::from("/tmp/test.db")));
        assert_eq!(
            run.session.to_mode(),
            Some(SessionMode::Resume("session-123".into()))
        );
    }

    #[test]
    fn cli_parses_mcp_global_socket_before_and_after_subcommand() {
        let before = Cli::try_parse_from(["ox", "mcp", "--socket", "/tmp/mcp.sock", "list"])
            .expect("parse ox mcp --socket before subcommand");
        assert!(matches!(
            before.command,
            Some(Command::Mcp {
                action: McpCommand::List { json: false },
                socket: Some(ref path),
            }) if path == &PathBuf::from("/tmp/mcp.sock")
        ));

        let after = Cli::try_parse_from([
            "ox",
            "mcp",
            "call",
            "demo__echo",
            "{}",
            "--socket",
            "/tmp/mcp.sock",
        ])
        .expect("parse ox mcp --socket after subcommand");
        assert!(matches!(
            after.command,
            Some(Command::Mcp {
                action: McpCommand::Call { ref tool, arguments: Some(ref args) },
                socket: Some(ref path),
            }) if tool == "demo__echo" && args == "{}" && path == &PathBuf::from("/tmp/mcp.sock")
        ));
    }

    #[test]
    fn cli_parses_sessions_subcommands() {
        let list = Cli::try_parse_from(["ox", "sessions", "list", "--session-db", "/tmp/ox.db"])
            .expect("parse ox sessions list");
        assert!(matches!(
            list.command,
            Some(Command::Sessions {
                action: SessionsCommand::List,
                session_db: Some(ref path),
            }) if path == &PathBuf::from("/tmp/ox.db")
        ));

        let show_full = Cli::try_parse_from([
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
            show_full.command,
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

        let show_epoch =
            Cli::try_parse_from(["ox", "sessions", "show", "session-42", "--epoch", "2"])
                .expect("parse ox sessions show --epoch");
        assert!(matches!(
            show_epoch.command,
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
    fn cli_rejects_conflicting_and_disallowed_flags() {
        let cases: &[(&str, &[&str])] = &[
            ("acp --fork", &["ox", "acp", "--fork"]),
            ("acp --session", &["ox", "acp", "--session", "abc"]),
            (
                "plugin test --timeout-ms 0",
                &["ox", "plugin", "test", "demo", "--timeout-ms", "0"],
            ),
            (
                "run --max-turns 0",
                &["ox", "run", "-p", "hi", "--max-turns", "0"],
            ),
            (
                "run --session + --continue",
                &["ox", "run", "-p", "hi", "--session", "s1", "--continue"],
            ),
            (
                "run --continue + --no-session",
                &["ox", "run", "-p", "hi", "--continue", "--no-session"],
            ),
            (
                "run --session + --no-session",
                &["ox", "run", "-p", "hi", "--session", "s1", "--no-session"],
            ),
            (
                "run --fork + --no-session",
                &["ox", "run", "-p", "hi", "--fork", "--no-session"],
            ),
            (
                "sessions show --full + --epoch",
                &[
                    "ox",
                    "sessions",
                    "show",
                    "session-42",
                    "--full",
                    "--epoch",
                    "1",
                ],
            ),
        ];

        for (label, argv) in cases {
            assert!(
                Cli::try_parse_from(*argv).is_err(),
                "{label} must be rejected"
            );
        }
    }

    #[test]
    fn resolve_session_mode_selects_expected_variant() {
        let cases = [
            ("default", SessionArgs::default(), Some(SessionMode::New)),
            (
                "no_session",
                SessionArgs {
                    no_session: true,
                    ..Default::default()
                },
                None,
            ),
            (
                "continue",
                SessionArgs {
                    continue_session: true,
                    ..Default::default()
                },
                Some(SessionMode::Continue),
            ),
            (
                "resume",
                SessionArgs {
                    session: Some("s1".into()),
                    ..Default::default()
                },
                Some(SessionMode::Resume("s1".into())),
            ),
            (
                "fork_latest",
                SessionArgs {
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::ForkLatest),
            ),
            (
                "fork_by_id",
                SessionArgs {
                    session: Some("s1".into()),
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::Fork("s1".into())),
            ),
        ];

        for (label, args, expected) in cases {
            assert_eq!(args.to_mode(), expected, "session mode case: {label}");
        }
    }

    #[tokio::test]
    async fn run_sessions_command_lists_and_deletes_from_db_path() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open store");
        store
            .create_session("session-99", "CLI test", TEST_MODEL, "/tmp")
            .expect("create session");
        drop(store);

        let mut stdout = Vec::new();
        run_sessions_command(SessionsCommand::List, Some(db_path.clone()), &mut stdout)
            .await
            .expect("list sessions");
        let listed = String::from_utf8(stdout).expect("utf8");
        assert!(listed.contains("session-99"));
        assert!(listed.contains(TEST_MODEL));

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Delete {
                id: "session-99".into(),
            },
            Some(db_path),
            &mut stdout,
        )
        .await
        .expect("delete session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Deleted session session-99\n"
        );
    }

    #[test]
    fn cli_parses_permissions_list_and_clear_flags() {
        let list_default =
            Cli::try_parse_from(["ox", "permissions", "list"]).expect("parse permissions list");
        assert!(matches!(
            list_default.command,
            Some(Command::Permissions {
                action: PermissionsCommand::List {
                    session: None,
                    project: None,
                    tool: None,
                    json: false,
                },
                state_db: None,
            })
        ));

        let list_filtered = Cli::try_parse_from([
            "ox",
            "permissions",
            "list",
            "--session",
            "s-1",
            "--tool",
            "bash",
            "--json",
            "--state-db",
            "/tmp/state.db",
        ])
        .expect("parse filtered permissions list");
        assert!(matches!(
            list_filtered.command,
            Some(Command::Permissions {
                action: PermissionsCommand::List {
                    session: Some(ref sid),
                    project: None,
                    tool: Some(ref tool),
                    json: true,
                },
                state_db: Some(ref db),
            }) if sid == "s-1" && tool == "bash" && db == &PathBuf::from("/tmp/state.db")
        ));

        let clear_session = Cli::try_parse_from(["ox", "permissions", "clear", "--session", "s-1"])
            .expect("parse clear --session");
        assert!(matches!(
            clear_session.command,
            Some(Command::Permissions {
                action: PermissionsCommand::Clear {
                    session: Some(ref sid),
                    project: None,
                    all: false,
                    tool: None,
                },
                state_db: None,
            }) if sid == "s-1"
        ));

        let clear_project = Cli::try_parse_from([
            "ox",
            "permissions",
            "clear",
            "--project",
            "/tmp/repo",
            "--tool",
            "write",
        ])
        .expect("parse clear --project");
        assert!(matches!(
            clear_project.command,
            Some(Command::Permissions {
                action: PermissionsCommand::Clear {
                    session: None,
                    project: Some(ref proj),
                    all: false,
                    tool: Some(ref tool),
                },
                state_db: None,
            }) if proj == &PathBuf::from("/tmp/repo") && tool == "write"
        ));

        let clear_all = Cli::try_parse_from(["ox", "permissions", "clear", "--all"])
            .expect("parse clear --all");
        assert!(matches!(
            clear_all.command,
            Some(Command::Permissions {
                action: PermissionsCommand::Clear {
                    session: None,
                    project: None,
                    all: true,
                    tool: None,
                },
                state_db: None,
            })
        ));
    }

    #[test]
    fn cli_rejects_invalid_permissions_scope_combinations() {
        for invalid in [
            vec![
                "ox",
                "permissions",
                "list",
                "--session",
                "s-1",
                "--project",
                "/tmp/repo",
            ],
            vec!["ox", "permissions", "clear"],
            vec!["ox", "permissions", "clear", "--session", "s-1", "--all"],
            vec![
                "ox",
                "permissions",
                "clear",
                "--session",
                "s-1",
                "--project",
                "/tmp/repo",
            ],
        ] {
            assert!(
                Cli::try_parse_from(&invalid).is_err(),
                "expected parse failure for {invalid:?}"
            );
        }
    }

    #[test]
    fn cli_parses_doctor_defaults_and_flags() {
        let default_cli = Cli::try_parse_from(["ox", "doctor"]).expect("parse default ox doctor");
        let Some(Command::Doctor(args)) = default_cli.command else {
            panic!("expected Doctor command");
        };
        assert_eq!(args.config, None);
        assert_eq!(args.cwd, None);
        assert!(!args.trust);
        assert_eq!(args.session_db, None);
        assert_eq!(args.state_db, None);
        assert!(!args.json);
        assert_eq!(args.trace_limit, 20);

        let full_cli = Cli::try_parse_from([
            "ox",
            "doctor",
            "-c",
            "/tmp/config.toml",
            "-C",
            "/tmp/work",
            "--trust",
            "--session-db",
            "/tmp/sessions.db",
            "--state-db",
            "/tmp/state.db",
            "--json",
            "--trace-limit",
            "5",
        ])
        .expect("parse full ox doctor");
        let Some(Command::Doctor(full)) = full_cli.command else {
            panic!("expected Doctor command");
        };
        assert_eq!(full.config, Some(PathBuf::from("/tmp/config.toml")));
        assert_eq!(full.cwd, Some(PathBuf::from("/tmp/work")));
        assert!(full.trust);
        assert_eq!(full.session_db, Some(PathBuf::from("/tmp/sessions.db")));
        assert_eq!(full.state_db, Some(PathBuf::from("/tmp/state.db")));
        assert!(full.json);
        assert_eq!(full.trace_limit, 5);
    }

    #[test]
    fn cli_parses_plugin_test_flags_and_trailing_args() {
        let default = Cli::try_parse_from(["ox", "plugin", "test", "demo"])
            .expect("parse default plugin test");
        assert!(matches!(
            default.command,
            Some(Command::Plugin {
                action: PluginCommand::Test(ref args),
            }) if args.target == "demo"
                && args.args.is_empty()
                && args.config.is_none()
                && args.timeout_ms == 5_000
                && args.plugin_config.is_none()
                && !args.json
        ));

        let full = Cli::try_parse_from([
            "ox",
            "plugin",
            "test",
            "/usr/local/bin/demo-plugin",
            "--config",
            "/tmp/ox.toml",
            "--timeout-ms",
            "1500",
            "--plugin-config",
            r#"{"mode":"strict"}"#,
            "--json",
            "--",
            "--serve",
            "--port",
            "8080",
        ])
        .expect("parse full plugin test");
        assert!(matches!(
            full.command,
            Some(Command::Plugin {
                action: PluginCommand::Test(ref args),
            }) if args.target == "/usr/local/bin/demo-plugin"
                && args.args == vec!["--serve", "--port", "8080"]
                && args.config == Some(PathBuf::from("/tmp/ox.toml"))
                && args.timeout_ms == 1_500
                && args.plugin_config.as_deref() == Some(r#"{"mode":"strict"}"#)
                && args.json
        ));

        assert!(
            Cli::try_parse_from(["ox", "plugin", "test"]).is_err(),
            "missing plugin test target must fail"
        );
    }

    #[test]
    fn cli_parses_sessions_live_with_and_without_json() {
        let plain = Cli::try_parse_from(["ox", "sessions", "live"]).expect("parse sessions live");
        assert!(matches!(
            plain.command,
            Some(Command::Sessions {
                action: SessionsCommand::Live { json: false },
                session_db: None,
            })
        ));

        let as_json = Cli::try_parse_from(["ox", "sessions", "live", "--json"])
            .expect("parse sessions live --json");
        assert!(matches!(
            as_json.command,
            Some(Command::Sessions {
                action: SessionsCommand::Live { json: true },
                session_db: None,
            })
        ));
    }
}
