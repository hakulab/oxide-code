//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod auth;
mod daemon;
mod doctor;
mod headless;
mod interactive;
mod logging;
mod mcp;
mod models;
mod plugin_test;
mod runtime;
mod sandbox_exec;
mod sessions;
#[cfg(test)]
pub(crate) mod test_support;
mod workspace;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use ox_core::client::{ReasoningEffort, Request, build_wire_with_auth};
use ox_core::message::Message;
use ox_core::session::SessionArchiveFilter;
use ox_core::trust::TrustDecision;

use crate::auth::{AuthArgs, run_auth_command, spawn_auth_plugin_for_name};
use crate::daemon::{AttachArgs, DaemonCommand, run_attach, run_daemon_command};
use crate::doctor::{DoctorArgs, run_doctor};
use crate::headless::{run_complete, run_headless};
use crate::interactive::{run_acp, run_chat};
use crate::mcp::{resolve_socket_path, run_mcp_auth, run_mcp_call, run_mcp_list};
use crate::models::{ModelsArgs, run_models_command};
use crate::plugin_test::{PluginTestArgs, run_plugin_test};
use crate::runtime::{ProviderLookup, resolve_default_config_path, resolve_provider};
use crate::sessions::{
    SessionMode, open_session_store, run_sessions_archive, run_sessions_delete, run_sessions_list,
    run_sessions_live, run_sessions_prune, run_sessions_show, run_sessions_unarchive,
    run_sessions_vacuum,
};
use crate::workspace::resolve_workspace_trust;

pub use crate::sandbox_exec::try_run_sandbox_exec;

/// Terminal-based AI coding assistant.
#[derive(Debug)]
struct Cli {
    config: Option<PathBuf>,
    command: Option<Command>,
    chat: ChatArgs,
}

#[derive(Debug, Parser)]
#[command(name = "ox", version, about)]
struct RawCli {
    /// Path to a TOML configuration file.
    #[arg(long, env = "OX_CONFIG", global = true)]
    config: Option<PathBuf>,
    /// Optional subcommand (defaults to interactive chat TUI).
    #[command(subcommand)]
    command: Option<Command>,
    /// Interactive chat flags used when no subcommand is specified.
    #[command(flatten)]
    chat: ChatArgs,
}

impl CommandFactory for Cli {
    fn command() -> clap::Command {
        RawCli::command()
    }

    fn command_for_update() -> clap::Command {
        RawCli::command_for_update()
    }
}

impl FromArgMatches for Cli {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        reject_root_chat_args_with_subcommand(matches)?;
        let raw = RawCli::from_arg_matches(matches)?;
        Ok(Self {
            config: raw.config,
            command: raw.command,
            chat: raw.chat,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        reject_root_chat_args_with_subcommand(matches)?;
        let mut raw = RawCli {
            config: self.config.take(),
            command: self.command.take(),
            chat: std::mem::take(&mut self.chat),
        };
        raw.update_from_arg_matches(matches)?;
        self.config = raw.config;
        self.command = raw.command;
        self.chat = raw.chat;
        Ok(())
    }
}

impl Parser for Cli {}

// Reject root chat-only flags before a subcommand while still permitting global flags
// (such as `--config`) in both positions, since clap's `args_conflicts_with_subcommands`
// rejects global args too.
fn reject_root_chat_args_with_subcommand(matches: &ArgMatches) -> Result<(), clap::Error> {
    let Some((subcommand, sub_matches)) = matches.subcommand() else {
        return Ok(());
    };
    let mut cmd = Cli::command();
    let sub_cmd = cmd.find_subcommand(subcommand);
    for id in matches.ids() {
        let root_arg = cmd.get_arguments().find(|arg| arg.get_id() == id);
        if root_arg.is_some_and(clap::Arg::is_global_set) {
            continue;
        }
        if matches.value_source(id.as_str()) != Some(ValueSource::CommandLine) {
            continue;
        }
        // Subcommand-scoped `global = true` flags (such as `auth -C` or `mcp --socket`)
        // propagate upward into the parent `ArgMatches` when they share an id with a root
        // chat flag. Allow them only when the subcommand's own flag is global and every
        // matched occurrence came from the subcommand rather than the root command.
        let from_subcommand_global = sub_cmd
            .and_then(|sc| sc.get_arguments().find(|arg| arg.get_id() == id))
            .is_some_and(clap::Arg::is_global_set)
            && sub_matches.try_contains_id(id.as_str()).unwrap_or(false)
            && sub_matches.value_source(id.as_str()) == Some(ValueSource::CommandLine)
            && matches
                .indices_of(id.as_str())
                .map(Iterator::collect::<Vec<_>>)
                == sub_matches
                    .indices_of(id.as_str())
                    .map(Iterator::collect::<Vec<_>>);
        if from_subcommand_global {
            continue;
        }
        let arg_display = root_arg.map_or_else(
            || format!("--{id}"),
            |arg| {
                arg.get_long()
                    .map(|long| format!("--{long}"))
                    .or_else(|| arg.get_short().map(|short| format!("-{short}")))
                    .unwrap_or_else(|| id.to_string())
            },
        );
        return Err(cmd.error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("the subcommand '{subcommand}' cannot be used with '{arg_display}'"),
        ));
    }
    Ok(())
}

/// Shared provider and model selection flags.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct ProviderArgs {
    /// Path to a TOML configuration file (populated from the top-level `--config` flag).
    #[arg(skip)]
    pub(crate) config: Option<PathBuf>,
    /// Model name or key in the configuration file.
    #[arg(short, long)]
    pub(crate) model: Option<String>,
    /// Named agent profile from configuration or `profiles/`.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Ignore any configured `default_profile` for this run.
    #[arg(long, conflicts_with = "profile")]
    pub(crate) no_profile: bool,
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
            bundled_package_dirs: None,
            cache_catalog_path: crate::runtime::CacheCatalogOverride::Default,
            project_root,
            model_arg: self.model.as_deref(),
            profile_arg: self.profile.as_deref(),
            no_profile: self.no_profile,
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

/// Shared session database and persistence toggle flags.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct SessionStorageArgs {
    /// Run without reading or persisting session state.
    #[arg(long)]
    pub(crate) no_session: bool,
    /// Override the SQLite session database path.
    #[arg(long)]
    pub(crate) session_db: Option<PathBuf>,
}

/// Session persistence flags for interactive chat (`ox` / `ox chat`).
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct ChatSessionArgs {
    /// Resume an existing session by identifier.
    #[arg(long, conflicts_with_all = ["continue_session", "resume", "no_session"])]
    pub(crate) session: Option<String>,
    /// Resume an existing session by identifier, or open the interactive picker when omitted.
    #[arg(
        short = 'r',
        long = "resume",
        num_args = 0..=1,
        value_name = "SESSION",
        conflicts_with_all = ["session", "continue_session", "no_session"]
    )]
    #[expect(
        clippy::option_option,
        reason = "clap requires Option<Option<T>> to represent an optional flag with an optional value"
    )]
    pub(crate) resume: Option<Option<String>>,
    /// Resume the most recently updated session.
    #[arg(
        short = 'c',
        long = "continue",
        conflicts_with_all = ["session", "resume", "no_session"]
    )]
    pub(crate) continue_session: bool,
    /// Fork the resumed or most recent session into a new session before running.
    #[arg(long, conflicts_with = "no_session")]
    pub(crate) fork: bool,
    /// Session database and persistence toggle flags.
    #[command(flatten)]
    pub(crate) storage: SessionStorageArgs,
}

impl ChatSessionArgs {
    pub(crate) fn to_mode(&self) -> Result<Option<SessionMode>> {
        if self.storage.no_session {
            return Ok(None);
        }
        if matches!(self.resume, Some(None)) {
            if self.fork {
                bail!(
                    "--fork with --resume requires a session ID (use --fork to fork the latest session, or press Ctrl+F inside the --resume picker)"
                );
            }
            return Ok(Some(SessionMode::Pick));
        }
        let target_id = self
            .session
            .as_deref()
            .or_else(|| self.resume.as_ref().and_then(Option::as_deref));
        Ok(Some(resolve_session_mode(
            target_id,
            self.continue_session,
            self.fork,
        )))
    }
}

/// Session persistence flags for headless runs (`ox run`).
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct RunSessionArgs {
    /// Resume an existing session by identifier.
    #[arg(long, conflicts_with_all = ["continue_session", "resume", "no_session"])]
    pub(crate) session: Option<String>,
    /// Resume an existing session by identifier.
    #[arg(
        short = 'r',
        long = "resume",
        value_name = "SESSION",
        conflicts_with_all = ["session", "continue_session", "no_session"]
    )]
    pub(crate) resume: Option<String>,
    /// Resume the most recently updated session.
    #[arg(
        short = 'c',
        long = "continue",
        conflicts_with_all = ["session", "resume", "no_session"]
    )]
    pub(crate) continue_session: bool,
    /// Fork the resumed or most recent session into a new session before running.
    #[arg(long, conflicts_with = "no_session")]
    pub(crate) fork: bool,
    /// Session database and persistence toggle flags.
    #[command(flatten)]
    pub(crate) storage: SessionStorageArgs,
}

impl RunSessionArgs {
    pub(crate) fn to_mode(&self) -> Option<SessionMode> {
        if self.storage.no_session {
            return None;
        }
        let target_id = self.session.as_deref().or(self.resume.as_deref());
        Some(resolve_session_mode(
            target_id,
            self.continue_session,
            self.fork,
        ))
    }
}

fn resolve_session_mode(
    target_id: Option<&str>,
    continue_session: bool,
    fork: bool,
) -> SessionMode {
    if fork {
        target_id.map_or(SessionMode::ForkLatest, |id| {
            SessionMode::Fork(id.to_owned())
        })
    } else if continue_session {
        SessionMode::Continue
    } else if let Some(id) = target_id {
        SessionMode::Resume(id.to_owned())
    } else {
        SessionMode::New
    }
}

/// Shared workspace flags for chat TUI, ACP server, and headless runs.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct WorkspaceArgs {
    /// Provider and model flags.
    #[command(flatten)]
    pub(crate) provider: ProviderArgs,
    /// Working directory for tools and workspace resources (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Maximum number of model turns per prompt (unlimited by default).
    #[arg(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub(crate) max_turns: Option<usize>,
    /// Trust the working directory to load project-local workspace configuration and extensions.
    #[arg(long)]
    pub(crate) trust: bool,
    /// Start the session in auto, plan, manual, or yolo mode.
    #[arg(long, value_name = "MODE")]
    pub(crate) mode: Option<ox_core::permissions::SessionMode>,
}

/// Shared daemon routing flags for `ox` / `ox chat`, `ox run`, and `ox acp`.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct DaemonFlags {
    /// Route the session through the local `ox daemon` (auto-starting if needed).
    #[arg(long, conflicts_with = "no_daemon")]
    pub(crate) daemon: bool,
    /// Run standalone without connecting to `ox daemon` (also settable via `OX_NO_DAEMON=1`).
    #[arg(long, conflicts_with = "daemon")]
    pub(crate) no_daemon: bool,
    /// Path to the `ox daemon` Unix domain socket.
    #[arg(long, env = "OX_DAEMON_SOCKET", value_name = "PATH")]
    pub(crate) socket: Option<PathBuf>,
}

/// Agent Client Protocol (ACP) stdio server flags.
#[derive(Debug, Args)]
pub(crate) struct AcpArgs {
    /// Workspace, provider, and model flags.
    #[command(flatten)]
    pub(crate) workspace: WorkspaceArgs,
    /// Session storage flags.
    #[command(flatten)]
    pub(crate) session: SessionStorageArgs,
    /// Daemon routing flags.
    #[command(flatten)]
    pub(crate) daemon: DaemonFlags,
}

/// Interactive chat TUI flags.
#[derive(Debug, Default, Args)]
pub(crate) struct ChatArgs {
    /// Workspace, provider, and model flags.
    #[command(flatten)]
    pub(crate) workspace: WorkspaceArgs,
    /// Session persistence flags.
    #[command(flatten)]
    pub(crate) session: ChatSessionArgs,
    /// Daemon routing flags.
    #[command(flatten)]
    pub(crate) daemon: DaemonFlags,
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
    pub(crate) session: RunSessionArgs,
    /// Daemon routing flags.
    #[command(flatten)]
    pub(crate) daemon: DaemonFlags,
    /// Submit the prompt to the daemon and detach immediately while the turn runs in background.
    #[arg(long, conflicts_with = "no_daemon")]
    pub(crate) detach: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve Agent Client Protocol (ACP) clients over stdio.
    Acp(AcpArgs),
    /// Attach to a live session hosted by `ox daemon`.
    Attach(AttachArgs),
    /// Manage plugin-backed provider authentication.
    Auth(AuthArgs),
    /// Launch the interactive terminal UI.
    Chat(ChatArgs),
    /// Send a single prompt to a configured provider and stream the response.
    Complete {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
    },
    /// Manage the local session host daemon.
    Daemon {
        /// Daemon subcommand action.
        #[command(subcommand)]
        action: DaemonCommand,
        /// Path to the `ox daemon` Unix domain socket.
        #[arg(long, env = "OX_DAEMON_SOCKET", global = true, value_name = "PATH")]
        socket: Option<PathBuf>,
    },
    /// Run offline read-only diagnostics for configuration, plugins, hooks, and storage.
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
    /// Inspect and sync the local model catalog.
    Models(ModelsArgs),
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
    /// Authenticate with an OAuth-enabled remote MCP server.
    Auth {
        /// Configured MCP server name.
        server: String,
        /// Working directory used to discover trusted project-local MCP configuration.
        #[arg(short = 'C', long)]
        cwd: Option<PathBuf>,
    },
    /// Call an MCP tool with JSON arguments from the command line or stdin.
    Call {
        /// Qualified tool name (`<server>__<tool>`).
        tool: String,
        /// JSON arguments object (reads from stdin when omitted or `-`).
        arguments: Option<String>,
    },
    /// List available MCP tools.
    List {
        /// Emit raw JSON.
        #[arg(long)]
        json: bool,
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

/// Flags for `ox sessions prune`.
#[derive(Debug, Default, Args)]
pub(crate) struct SessionPruneArgs {
    /// Delete sessions not updated within this duration (for example `30d`, `24h`, `90m`, `60s`).
    #[arg(long, value_name = "DURATION")]
    pub(crate) older_than: Option<String>,
    /// Keep at least the N most recently updated sessions.
    #[arg(long, value_name = "N")]
    pub(crate) keep_latest: Option<usize>,
    /// Restrict pruning to archived sessions only.
    #[arg(long)]
    pub(crate) archived_only: bool,
    /// Report sessions and orphaned blobs that would be deleted without modifying the database.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List persisted sessions ordered by last update time.
    List {
        /// Show only archived sessions.
        #[arg(long, conflicts_with = "all")]
        archived: bool,
        /// Show both active and archived sessions.
        #[arg(long, conflicts_with = "archived")]
        all: bool,
    },
    /// List currently running `ox` sessions registered for peer messaging.
    Live {
        /// Emit raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show persisted messages for a session.
    Show(SessionShowArgs),
    /// Archive a persisted session to hide it from default listings.
    Archive {
        /// Identifier of the session to archive.
        id: String,
    },
    /// Unarchive a previously archived session.
    Unarchive {
        /// Identifier of the session to unarchive.
        id: String,
    },
    /// Delete a persisted session and its messages.
    Delete {
        /// Identifier of the session to delete.
        id: String,
    },
    /// Prune persisted sessions and unreferenced attachment blobs by retention policy.
    Prune(SessionPruneArgs),
    /// Compact the session database with VACUUM and truncate its WAL sidecar.
    Vacuum,
}

#[derive(Debug, Subcommand)]
enum PluginCommand {
    /// Run protocol conformance checks against a plugin executable or configured plugin name.
    Test(PluginTestArgs),
}

/// Parses CLI arguments from the process environment and dispatches the selected command.
pub async fn run() -> Result<()> {
    let matches = Cli::command().get_matches();
    let config_from_cli = config_passed_on_cli(&matches);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    let log_mode = match cli.command {
        None | Some(Command::Chat(_)) => logging::LogMode::Tui,
        Some(Command::Attach(ref attach))
            if !attach.raw && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() =>
        {
            logging::LogMode::Tui
        }
        Some(
            Command::Acp(_)
            | Command::Attach(_)
            | Command::Auth(_)
            | Command::Complete { .. }
            | Command::Daemon { .. }
            | Command::Doctor(_)
            | Command::Mcp { .. }
            | Command::Models(_)
            | Command::Plugin { .. }
            | Command::Run(_)
            | Command::Sessions { .. },
        ) => logging::LogMode::Headless,
    };
    logging::init(log_mode);
    logging::install_panic_hook();
    Box::pin(dispatch(cli, config_from_cli)).await
}

fn config_passed_on_cli(matches: &ArgMatches) -> bool {
    matches.value_source("config") == Some(ValueSource::CommandLine)
}

async fn dispatch(cli: Cli, config_from_cli: bool) -> Result<()> {
    match cli.command {
        Some(Command::Acp(mut acp)) => {
            acp.workspace.provider.config = cli.config;
            Box::pin(run_acp(acp, config_from_cli)).await
        }
        Some(Command::Attach(mut attach)) => {
            attach.config = cli.config;
            run_attach(attach, std::io::stdout(), std::io::stderr()).await
        }
        Some(Command::Auth(mut auth)) => {
            auth.config = cli.config;
            run_auth_command(auth, std::io::stdout(), std::io::stderr()).await
        }
        Some(Command::Chat(mut chat)) => {
            chat.workspace.provider.config = cli.config;
            run_chat(chat, config_from_cli).await
        }
        Some(Command::Complete { mut common }) => {
            common.provider.config = cli.config;
            run_complete_command(common).await
        }
        Some(Command::Daemon { action, socket }) => {
            run_daemon_command(action, socket, cli.config, std::io::stdout()).await
        }
        Some(Command::Doctor(mut args)) => {
            args.config = cli.config;
            run_doctor(args, std::io::stdout()).await
        }
        Some(Command::Mcp { action, socket }) => run_mcp_command(action, socket, cli.config).await,
        Some(Command::Models(args)) => run_models_command(args, std::io::stdout()).await,
        Some(Command::Plugin { action }) => match action {
            PluginCommand::Test(mut args) => {
                args.config = cli.config;
                run_plugin_test(args, std::io::stdout()).await
            }
        },
        Some(Command::Run(mut args)) => {
            args.workspace.provider.config = cli.config;
            run_headless(args, config_from_cli).await
        }
        Some(Command::Sessions { action, session_db }) => {
            run_sessions_command(action, session_db, std::io::stdout()).await
        }
        None => {
            let mut chat = cli.chat;
            chat.workspace.provider.config = cli.config;
            run_chat(chat, config_from_cli).await
        }
    }
}

async fn run_complete_command(common: PromptArgs) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let trust = cwd.as_deref().map_or(TrustDecision::Untrusted, |dir| {
        resolve_workspace_trust(dir, false)
    });
    let project_root = (trust == TrustDecision::Allowed)
        .then_some(cwd.as_deref())
        .flatten();
    let mut lookup = common.provider.to_lookup(project_root);
    lookup.default_config_path = resolve_default_config_path();
    let runtime = resolve_provider(lookup).await?;
    let auth_client = if let Some(plugin_name) = runtime.model.provider.configured_auth_plugin() {
        let workdir = cwd.as_deref().unwrap_or_else(|| Path::new("."));
        let client = spawn_auth_plugin_for_name(
            plugin_name,
            &runtime.extensions.configured_plugins,
            workdir,
            trust,
            std::io::stderr(),
        )
        .await?;
        runtime
            .auth_registry
            .sync_from_clients(std::slice::from_ref(&client));
        Some(client)
    } else {
        None
    };
    let wire = build_wire_with_auth(
        runtime.subagent.active_provider.clone(),
        runtime.model.provider,
        Some(runtime.auth_registry),
    )?;
    let system = common.provider.system.or_else(|| {
        runtime
            .active_profile
            .as_ref()
            .and_then(|active| active.profile.system_prompt.as_deref())
            .map(|body| {
                let cwd_str = cwd
                    .as_deref()
                    .map(|path| path.to_string_lossy())
                    .unwrap_or_default();
                let mut vars = vec![("model", runtime.model.wire_model.as_str())];
                if !cwd_str.is_empty() {
                    vars.push(("cwd", cwd_str.as_ref()));
                }
                ox_core::prompt::render_template(body, &vars)
            })
    });
    let req = Request {
        model: runtime.model.wire_model,
        system,
        messages: vec![Message::user(common.prompt)],
        tools: Vec::new(),
        server_tools: runtime.model.server_tools,
        extra_body: runtime.model.extra_body,
        max_output_tokens: runtime.model.max_output_tokens,
        reasoning_effort: runtime.model.reasoning_effort,
        prompt_cache_key: None,
    };
    let result = run_complete(&*wire, req, std::io::stdout()).await;
    if let Some(client) = auth_client {
        _ = client.shutdown().await;
    }
    result
}

async fn run_mcp_command(
    action: McpCommand,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
) -> Result<()> {
    match action {
        McpCommand::Auth { server, cwd } => {
            run_mcp_auth(socket.as_deref(), &server, cwd, config, std::io::stdout()).await
        }
        McpCommand::Call { tool, arguments } => {
            let socket_path = resolve_socket_path(socket)?;
            run_mcp_call(
                &socket_path,
                &tool,
                arguments.as_deref(),
                std::io::stdin(),
                std::io::stdout(),
            )
            .await
        }
        McpCommand::List { json } => {
            let socket_path = resolve_socket_path(socket)?;
            run_mcp_list(&socket_path, json, std::io::stdout()).await
        }
    }
}

async fn run_sessions_command(
    action: SessionsCommand,
    session_db: Option<PathBuf>,
    stdout: impl std::io::Write,
) -> Result<()> {
    match action {
        SessionsCommand::Live { json } => return run_sessions_live(json, stdout).await,
        SessionsCommand::Prune(args) => return run_sessions_prune(session_db, &args, stdout).await,
        _ => {}
    }
    let store = open_session_store(session_db)?;
    match action {
        SessionsCommand::List { archived, all } => {
            let filter = if archived {
                SessionArchiveFilter::Archived
            } else if all {
                SessionArchiveFilter::All
            } else {
                SessionArchiveFilter::Active
            };
            run_sessions_list(&store, filter, stdout)
        }
        SessionsCommand::Live { .. } | SessionsCommand::Prune(_) => unreachable!(),
        SessionsCommand::Show(args) => run_sessions_show(&store, &args, stdout),
        SessionsCommand::Archive { id } => run_sessions_archive(&store, &id, stdout),
        SessionsCommand::Unarchive { id } => run_sessions_unarchive(&store, &id, stdout),
        SessionsCommand::Delete { id } => run_sessions_delete(&store, &id, stdout),
        SessionsCommand::Vacuum => run_sessions_vacuum(&store, stdout),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::{CommandFactory as _, Parser as _};
    use ox_core::session::SessionStore;
    use ox_core::test_support::TEST_MODEL;
    use tempfile::TempDir;

    use super::{
        ChatSessionArgs, Cli, Command, McpCommand, PluginCommand, RunSessionArgs,
        SessionStorageArgs, SessionsCommand, config_passed_on_cli, run_sessions_command,
    };
    use crate::auth::AuthCommand;
    use crate::sessions::SessionMode;

    #[test]
    fn cli_command_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn cli_parses_global_config_before_and_after_subcommands_and_tracks_source() {
        for (label, argv) in [
            ("root chat", &["ox", "--config", "/tmp/ox.toml"][..]),
            (
                "before auth status",
                &["ox", "--config", "/tmp/ox.toml", "auth", "status"][..],
            ),
            (
                "after auth status",
                &["ox", "auth", "status", "--config", "/tmp/ox.toml"][..],
            ),
            (
                "before doctor",
                &["ox", "--config", "/tmp/ox.toml", "doctor"][..],
            ),
            (
                "after doctor",
                &["ox", "doctor", "--config", "/tmp/ox.toml"][..],
            ),
            (
                "before run",
                &["ox", "--config", "/tmp/ox.toml", "run", "-p", "hi"][..],
            ),
            (
                "after run",
                &["ox", "run", "-p", "hi", "--config", "/tmp/ox.toml"][..],
            ),
        ] {
            let matches = Cli::command()
                .try_get_matches_from(argv)
                .unwrap_or_else(|err| panic!("{label}: {err}"));
            assert!(
                config_passed_on_cli(&matches),
                "{label}: config_passed_on_cli must be true"
            );
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(
                cli.config,
                Some(PathBuf::from("/tmp/ox.toml")),
                "{label}: parsed config mismatch"
            );
        }

        let omitted = Cli::command()
            .mut_arg("config", |arg| arg.env(None::<&str>))
            .try_get_matches_from(["ox", "doctor"])
            .expect("parse ox doctor");
        assert!(!config_passed_on_cli(&omitted));

        let from_default = Cli::command()
            .mut_arg("config", |arg| {
                arg.env(None::<&str>).default_value("/tmp/default.toml")
            })
            .try_get_matches_from(["ox", "doctor"])
            .expect("parse ox doctor with non-CLI config source");
        assert!(!config_passed_on_cli(&from_default));
        assert_eq!(
            Cli::command()
                .get_arguments()
                .find(|arg| arg.get_id() == "config")
                .and_then(clap::Arg::get_env),
            Some(std::ffi::OsStr::new("OX_CONFIG"))
        );
    }

    #[test]
    fn cli_parses_auth_subcommands_and_global_flags() {
        let login = Cli::try_parse_from([
            "ox",
            "auth",
            "login",
            "openai-sub",
            "--device",
            "--no-browser",
            "--config",
            "/tmp/ox.toml",
            "-C",
            "/tmp",
        ])
        .expect("parse ox auth login");
        assert_eq!(login.config, Some(PathBuf::from("/tmp/ox.toml")));
        assert!(matches!(
            login.command,
            Some(Command::Auth(ref auth))
                if auth.cwd == Some(PathBuf::from("/tmp"))
                    && matches!(
                        auth.action,
                        AuthCommand::Login {
                            provider: Some(ref provider),
                            device: true,
                            no_browser: true,
                        } if provider == "openai-sub"
                    )
        ));

        let status = Cli::try_parse_from(["ox", "auth", "--config", "/tmp/ox.toml", "status"])
            .expect("parse ox auth status");
        assert_eq!(status.config, Some(PathBuf::from("/tmp/ox.toml")));
        assert!(matches!(
            status.command,
            Some(Command::Auth(ref auth))
                if matches!(auth.action, AuthCommand::Status { provider: None })
        ));

        let logout = Cli::try_parse_from(["ox", "auth", "logout", "openai-sub"])
            .expect("parse ox auth logout");
        assert!(matches!(
            logout.command,
            Some(Command::Auth(ref auth))
                if matches!(
                    auth.action,
                    AuthCommand::Logout {
                        provider: Some(ref provider),
                    } if provider == "openai-sub"
                )
        ));
    }

    #[test]
    fn cli_parses_chat_daemon_flags_and_attach_raw() {
        let chat_daemon = Cli::try_parse_from(["ox", "--daemon", "--socket", "/tmp/d.sock"])
            .expect("chat --daemon");
        assert!(chat_daemon.command.is_none());
        assert!(chat_daemon.chat.daemon.daemon);
        assert!(!chat_daemon.chat.daemon.no_daemon);
        assert_eq!(
            chat_daemon.chat.daemon.socket,
            Some(PathBuf::from("/tmp/d.sock"))
        );

        let chat_no_daemon =
            Cli::try_parse_from(["ox", "chat", "--no-daemon"]).expect("chat --no-daemon");
        assert!(matches!(
            chat_no_daemon.command,
            Some(Command::Chat(ref chat)) if !chat.daemon.daemon && chat.daemon.no_daemon
        ));

        assert!(
            Cli::try_parse_from(["ox", "--daemon", "--no-daemon"]).is_err(),
            "--daemon and --no-daemon must conflict"
        );

        let attach_raw = Cli::try_parse_from(["ox", "attach", "s-1", "--observer", "--raw"])
            .expect("attach --raw");
        assert!(matches!(
            attach_raw.command,
            Some(Command::Attach(ref attach))
                if attach.session_id.as_deref() == Some("s-1") && attach.observer && attach.raw
        ));

        let attach_zero_arg = Cli::try_parse_from(["ox", "attach"]).expect("attach zero-arg");
        assert!(matches!(
            attach_zero_arg.command,
            Some(Command::Attach(ref attach))
                if attach.session_id.is_none() && !attach.observer && !attach.raw
        ));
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

        let auth_standalone =
            Cli::try_parse_from(["ox", "mcp", "auth", "github"]).expect("parse ox mcp auth github");
        assert!(matches!(
            auth_standalone.command,
            Some(Command::Mcp {
                action: McpCommand::Auth { ref server, cwd: None },
                socket: None,
            }) if server == "github"
        ));

        let auth_socket =
            Cli::try_parse_from(["ox", "mcp", "--socket", "/tmp/mcp.sock", "auth", "github"])
                .expect("parse ox mcp --socket auth github");
        assert!(matches!(
            auth_socket.command,
            Some(Command::Mcp {
                action: McpCommand::Auth { ref server, .. },
                socket: Some(ref path),
            }) if server == "github" && path == &PathBuf::from("/tmp/mcp.sock")
        ));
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
        assert_eq!(full.config, Some(PathBuf::from("/tmp/ox.toml")));
        assert!(matches!(
            full.command,
            Some(Command::Plugin {
                action: PluginCommand::Test(ref args),
            }) if args.target == "/usr/local/bin/demo-plugin"
                && args.args == vec!["--serve", "--port", "8080"]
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
            (
                "root --model before run subcommand",
                &["ox", "--model", TEST_MODEL, "run", "-p", "hi"],
            ),
            (
                "root --config plus --model before run subcommand",
                &[
                    "ox",
                    "--config",
                    "/tmp/ox.toml",
                    "--model",
                    TEST_MODEL,
                    "run",
                    "-p",
                    "hi",
                ],
            ),
            (
                "root --model repeated on run subcommand",
                &[
                    "ox",
                    "--model",
                    TEST_MODEL,
                    "run",
                    "--model",
                    "alt-model",
                    "-p",
                    "hi",
                ],
            ),
            (
                "root -C before sessions live subcommand",
                &["ox", "-C", "/nonexistent", "sessions", "live"],
            ),
            (
                "root --no-session before acp subcommand",
                &["ox", "--no-session", "acp"],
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
    fn cli_parses_continue_and_resume_session_flags() {
        let root_continue = Cli::try_parse_from(["ox", "-c"]).expect("parse ox -c");
        assert!(root_continue.command.is_none());
        assert_eq!(
            root_continue.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Continue)
        );

        let root_pick = Cli::try_parse_from(["ox", "-r"]).expect("parse ox -r");
        assert!(root_pick.command.is_none());
        assert_eq!(
            root_pick.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Pick)
        );

        let root_resume_short = Cli::try_parse_from(["ox", "-r", "s1"]).expect("parse ox -r s1");
        assert_eq!(
            root_resume_short.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Resume("s1".into()))
        );

        let root_resume_eq =
            Cli::try_parse_from(["ox", "--resume=s1"]).expect("parse ox --resume=s1");
        assert_eq!(
            root_resume_eq.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Resume("s1".into()))
        );

        let root_pick_with_model =
            Cli::try_parse_from(["ox", "-r", "--model", "m"]).expect("parse ox -r --model m");
        assert_eq!(
            root_pick_with_model.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Pick)
        );
        assert_eq!(
            root_pick_with_model
                .chat
                .workspace
                .provider
                .model
                .as_deref(),
            Some("m")
        );

        let root_resume_fork =
            Cli::try_parse_from(["ox", "-r", "s1", "--fork"]).expect("parse ox -r s1 --fork");
        assert_eq!(
            root_resume_fork.chat.session.to_mode().expect("mode"),
            Some(SessionMode::Fork("s1".into()))
        );

        let root_continue_fork =
            Cli::try_parse_from(["ox", "-c", "--fork"]).expect("parse ox -c --fork");
        assert_eq!(
            root_continue_fork.chat.session.to_mode().expect("mode"),
            Some(SessionMode::ForkLatest)
        );

        let root_pick_fork = Cli::try_parse_from(["ox", "-r", "--fork"])
            .expect("ox -r --fork parses before mode validation");
        let err = root_pick_fork
            .chat
            .session
            .to_mode()
            .expect_err("ox -r --fork must fail mode resolution");
        assert!(
            err.to_string()
                .contains("--fork with --resume requires a session ID"),
            "unexpected error: {err}"
        );

        let chat_pick = Cli::try_parse_from(["ox", "chat", "-r"]).expect("parse ox chat -r");
        assert!(matches!(
            chat_pick.command,
            Some(Command::Chat(ref chat))
                if chat.session.to_mode().expect("mode") == Some(SessionMode::Pick)
        ));

        let run_continue =
            Cli::try_parse_from(["ox", "run", "-c", "-p", "hi"]).expect("parse ox run -c -p hi");
        assert!(matches!(
            run_continue.command,
            Some(Command::Run(ref run)) if run.session.to_mode() == Some(SessionMode::Continue)
        ));

        let run_resume = Cli::try_parse_from(["ox", "run", "-r", "s1", "-p", "hi"])
            .expect("parse ox run -r s1 -p hi");
        assert!(matches!(
            run_resume.command,
            Some(Command::Run(ref run))
                if run.session.to_mode() == Some(SessionMode::Resume("s1".into()))
        ));
    }

    #[test]
    fn cli_rejects_conflicting_session_and_removed_config_short_flags() {
        let cases: &[(&str, &[&str])] = &[
            ("run -r without value", &["ox", "run", "-r", "-p", "hi"]),
            (
                "run --session + --continue",
                &["ox", "run", "-p", "hi", "--session", "s1", "--continue"],
            ),
            (
                "run --session + --resume",
                &["ox", "run", "-p", "hi", "--session", "s1", "--resume", "s2"],
            ),
            (
                "run --resume + --continue",
                &["ox", "run", "-p", "hi", "-r", "s1", "-c"],
            ),
            (
                "run --resume + --no-session",
                &["ox", "run", "-p", "hi", "-r", "s1", "--no-session"],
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
                "chat --session + --resume",
                &["ox", "--session", "s1", "--resume", "s2"],
            ),
            (
                "chat --session + --continue",
                &["ox", "--session", "s1", "-c"],
            ),
            ("chat --resume + --continue", &["ox", "-r", "-c"]),
            ("chat --resume id + --continue", &["ox", "-r", "s1", "-c"]),
            (
                "chat --resume + --no-session",
                &["ox", "-r", "--no-session"],
            ),
            (
                "chat --continue + --no-session",
                &["ox", "-c", "--no-session"],
            ),
            (
                "chat --session + --no-session",
                &["ox", "--session", "s1", "--no-session"],
            ),
            (
                "chat --fork + --no-session",
                &["ox", "--fork", "--no-session"],
            ),
            (
                "chat -c with config path value",
                &["ox", "-c", "/tmp/ox.toml"],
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
    fn resolve_chat_session_mode_selects_expected_variant() {
        let chat_cases = [
            (
                "default",
                ChatSessionArgs::default(),
                Some(SessionMode::New),
            ),
            (
                "no_session",
                ChatSessionArgs {
                    storage: SessionStorageArgs {
                        no_session: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None,
            ),
            (
                "pick",
                ChatSessionArgs {
                    resume: Some(None),
                    ..Default::default()
                },
                Some(SessionMode::Pick),
            ),
            (
                "continue",
                ChatSessionArgs {
                    continue_session: true,
                    ..Default::default()
                },
                Some(SessionMode::Continue),
            ),
            (
                "resume_by_session",
                ChatSessionArgs {
                    session: Some("s1".into()),
                    ..Default::default()
                },
                Some(SessionMode::Resume("s1".into())),
            ),
            (
                "resume_by_flag",
                ChatSessionArgs {
                    resume: Some(Some("s1".into())),
                    ..Default::default()
                },
                Some(SessionMode::Resume("s1".into())),
            ),
            (
                "fork_latest",
                ChatSessionArgs {
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::ForkLatest),
            ),
            (
                "fork_by_session",
                ChatSessionArgs {
                    session: Some("s1".into()),
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::Fork("s1".into())),
            ),
            (
                "fork_by_resume",
                ChatSessionArgs {
                    resume: Some(Some("s1".into())),
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::Fork("s1".into())),
            ),
        ];

        for (label, args, expected) in chat_cases {
            assert_eq!(
                args.to_mode().expect("valid chat session args"),
                expected,
                "chat session mode case: {label}"
            );
        }
    }

    #[test]
    fn resolve_run_session_mode_selects_expected_variant() {
        let run_cases = [
            ("default", RunSessionArgs::default(), Some(SessionMode::New)),
            (
                "no_session",
                RunSessionArgs {
                    storage: SessionStorageArgs {
                        no_session: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None,
            ),
            (
                "continue",
                RunSessionArgs {
                    continue_session: true,
                    ..Default::default()
                },
                Some(SessionMode::Continue),
            ),
            (
                "resume_by_session",
                RunSessionArgs {
                    session: Some("s1".into()),
                    ..Default::default()
                },
                Some(SessionMode::Resume("s1".into())),
            ),
            (
                "resume_by_flag",
                RunSessionArgs {
                    resume: Some("s1".into()),
                    ..Default::default()
                },
                Some(SessionMode::Resume("s1".into())),
            ),
            (
                "fork_latest",
                RunSessionArgs {
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::ForkLatest),
            ),
            (
                "fork_by_session",
                RunSessionArgs {
                    session: Some("s1".into()),
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::Fork("s1".into())),
            ),
            (
                "fork_by_resume",
                RunSessionArgs {
                    resume: Some("s1".into()),
                    fork: true,
                    ..Default::default()
                },
                Some(SessionMode::Fork("s1".into())),
            ),
        ];

        for (label, args, expected) in run_cases {
            assert_eq!(args.to_mode(), expected, "run session mode case: {label}");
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
        run_sessions_command(
            SessionsCommand::List {
                archived: false,
                all: false,
            },
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("list sessions");
        let listed = String::from_utf8(stdout).expect("utf8");
        assert!(listed.contains("session-99"));
        assert!(listed.contains(TEST_MODEL));

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Archive {
                id: "session-99".into(),
            },
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("archive session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Archived session session-99\n"
        );

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::List {
                archived: true,
                all: false,
            },
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("list archived sessions");
        assert!(
            String::from_utf8(stdout)
                .expect("utf8")
                .contains("session-99")
        );

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Unarchive {
                id: "session-99".into(),
            },
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("unarchive session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Unarchived session session-99\n"
        );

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
    fn cli_parses_sessions_archive_unarchive_and_list_flags() {
        let list_archived_cli = Cli::try_parse_from(["ox", "sessions", "list", "--archived"])
            .expect("parse --archived");
        assert!(matches!(
            list_archived_cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::List {
                    archived: true,
                    all: false,
                },
                ..
            })
        ));

        let list_all_cli =
            Cli::try_parse_from(["ox", "sessions", "list", "--all"]).expect("parse --all");
        assert!(matches!(
            list_all_cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::List {
                    archived: false,
                    all: true,
                },
                ..
            })
        ));

        assert!(
            Cli::try_parse_from(["ox", "sessions", "list", "--archived", "--all"]).is_err(),
            "--archived and --all must conflict"
        );

        let archive_cli =
            Cli::try_parse_from(["ox", "sessions", "archive", "s-1"]).expect("parse archive");
        assert!(matches!(
            archive_cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::Archive { id },
                ..
            }) if id == "s-1"
        ));

        let unarchive_cli =
            Cli::try_parse_from(["ox", "sessions", "unarchive", "s-1"]).expect("parse unarchive");
        assert!(matches!(
            unarchive_cli.command,
            Some(Command::Sessions {
                action: SessionsCommand::Unarchive { id },
                ..
            }) if id == "s-1"
        ));
    }

    #[tokio::test]
    async fn run_sessions_command_dispatches_prune_and_vacuum() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open store");
        store
            .create_session("s-old", "Old archived", TEST_MODEL, "/work")
            .expect("create s-old");
        store
            .create_session("s-active", "Active", TEST_MODEL, "/work")
            .expect("create s-active");
        store.archive_session("s-old").expect("archive s-old");
        drop(store);

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Prune(super::SessionPruneArgs {
                archived_only: true,
                dry_run: true,
                ..Default::default()
            }),
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("dry-run prune");
        let dry_output = String::from_utf8(stdout).expect("utf8");
        assert!(dry_output.contains("Dry run: would prune 1 session(s)"));
        assert!(dry_output.contains("s-old"));

        let mut stdout = Vec::new();
        run_sessions_command(
            SessionsCommand::Prune(super::SessionPruneArgs {
                archived_only: true,
                ..Default::default()
            }),
            Some(db_path.clone()),
            &mut stdout,
        )
        .await
        .expect("execute prune");
        let prune_output = String::from_utf8(stdout).expect("utf8");
        assert!(prune_output.contains("Pruned 1 session(s)"));

        let mut stdout = Vec::new();
        run_sessions_command(SessionsCommand::Vacuum, Some(db_path), &mut stdout)
            .await
            .expect("vacuum");
        let vacuum_output = String::from_utf8(stdout).expect("utf8");
        assert!(vacuum_output.contains("Vacuumed session database:"));
        assert!(vacuum_output.contains("reclaimed"));
    }

    #[test]
    fn cli_parses_no_profile_and_rejects_conflict_with_profile() {
        let parsed = Cli::try_parse_from(["ox", "--no-profile"]).expect("parse --no-profile");
        assert!(parsed.chat.workspace.provider.no_profile);
        assert_eq!(parsed.chat.workspace.provider.profile, None);

        let err = Cli::try_parse_from(["ox", "--profile", "coding", "--no-profile"])
            .expect_err("--profile and --no-profile must conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
