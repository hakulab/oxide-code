//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod mcp;
mod sessions;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt as _;

use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_TURNS};
use ox_core::catalog::ModelCatalog;
use ox_core::client::anthropic::AnthropicWire;
use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{ReasoningEffort, Request, ResponseEvent, Wire};
use ox_core::config::{Config, ProviderConfig, ProviderWire};
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::message::Message;
use ox_core::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginConfig, register_plugin_tools,
};
use ox_core::session::SessionStore;
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_tui::Theme;

use crate::mcp::{resolve_socket_path, run_mcp_call, run_mcp_list};
use crate::sessions::{
    SessionMode, persist_new_messages, prepare_session, resolve_session_db_path,
    run_sessions_delete, run_sessions_list,
};

const CONFIG_DIR_NAME: &str = "ox";
const CONFIG_FILENAME: &str = "config.toml";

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
#[derive(Debug, Args)]
struct ProviderArgs {
    /// Path to a TOML configuration file.
    #[arg(short, long, env = "OX_CONFIG")]
    config: Option<PathBuf>,
    /// Model name or key in the configuration file.
    #[arg(short, long)]
    model: Option<String>,
    /// Optional system instruction.
    #[arg(short, long)]
    system: Option<String>,
    /// Optional base URL override for the provider.
    #[arg(long)]
    base_url: Option<String>,
    /// Optional API key fallback used when no credential is set in the config file.
    #[arg(long)]
    api_key: Option<String>,
    /// Optional reasoning effort level (off, minimal, low, medium, high, xhigh, max).
    #[arg(long)]
    reasoning_effort: Option<ReasoningEffort>,
}

/// Shared prompt and provider selection flags.
#[derive(Debug, Args)]
struct PromptArgs {
    /// Prompt text to send to the model.
    #[arg(short, long)]
    prompt: String,
    /// Provider and model flags.
    #[command(flatten)]
    provider: ProviderArgs,
}

/// Interactive chat TUI flags.
#[derive(Debug, Args)]
struct ChatArgs {
    /// Provider and model flags.
    #[command(flatten)]
    provider: ProviderArgs,
    /// Working directory for built-in tools (defaults to current directory).
    #[arg(short = 'C', long)]
    cwd: Option<PathBuf>,
    /// Maximum number of model turns per prompt.
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
    max_turns: usize,
}

#[derive(Debug, Subcommand)]
enum Command {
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
    Run {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
        /// Working directory for built-in tools (defaults to current directory).
        #[arg(short = 'C', long)]
        cwd: Option<PathBuf>,
        /// Maximum number of model turns.
        #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
        max_turns: usize,
        /// Resume an existing session by identifier.
        #[arg(long, conflicts_with_all = ["continue_session", "no_session"])]
        session: Option<String>,
        /// Resume the most recently updated session.
        #[arg(long = "continue", conflicts_with_all = ["session", "no_session"])]
        continue_session: bool,
        /// Run without reading or persisting session state.
        #[arg(long, conflicts_with_all = ["session", "continue_session"])]
        no_session: bool,
        /// Override the SQLite session database path.
        #[arg(long)]
        session_db: Option<PathBuf>,
    },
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

#[derive(Debug, Subcommand)]
enum SessionsCommand {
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
            let runtime = resolve_provider(
                common.provider.config,
                common.provider.model.as_deref(),
                common.provider.base_url,
                common.provider.api_key,
            )
            .await?;
            let cwd = std::env::current_dir().ok();
            let reasoning_effort = resolve_reasoning_effort(
                cwd.as_deref(),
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

        Some(Command::Run {
            common,
            cwd,
            max_turns,
            session,
            continue_session,
            no_session,
            session_db,
        }) => {
            let workdir = resolve_workdir(cwd)?;
            let session_mode = resolve_session_mode(session, continue_session, no_session);
            let store = open_session_store(&session_mode, session_db)?;
            let runtime = resolve_provider(
                common.provider.config,
                common.provider.model.as_deref(),
                common.provider.base_url,
                common.provider.api_key,
            )
            .await?;
            let reasoning_effort = resolve_reasoning_effort(
                Some(&workdir),
                &runtime.wire_model,
                common.provider.reasoning_effort,
                runtime.reasoning_effort,
            )?;
            let wire = build_wire(runtime.provider)?;
            let agent_cfg = AgentConfig {
                model: runtime.wire_model,
                system: common.provider.system,
                max_output_tokens: runtime.max_output_tokens,
                reasoning_effort,
                max_turns,
            };
            run_agent(
                wire,
                workdir,
                agent_cfg,
                common.prompt,
                store.as_ref(),
                &session_mode,
                runtime.hooks,
                runtime.plugins,
            )
            .await
        }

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

fn open_session_store(
    session_mode: &SessionMode,
    session_db: Option<PathBuf>,
) -> Result<Option<SessionStore>> {
    if *session_mode == SessionMode::Ephemeral {
        return Ok(None);
    }

    let db_path = resolve_session_db_path(session_db)?;
    let store = SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))?;
    Ok(Some(store))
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

fn resolve_session_mode(
    session: Option<String>,
    continue_session: bool,
    no_session: bool,
) -> SessionMode {
    if no_session {
        SessionMode::Ephemeral
    } else if continue_session {
        SessionMode::Continue
    } else if let Some(id) = session {
        SessionMode::Resume(id)
    } else {
        SessionMode::New
    }
}

async fn run_acp(acp: ChatArgs) -> Result<()> {
    let default_workdir = resolve_workdir(acp.cwd)?;
    let runtime = resolve_provider(
        acp.provider.config,
        acp.provider.model.as_deref(),
        acp.provider.base_url,
        acp.provider.api_key,
    )
    .await?;
    let wire = build_wire(runtime.provider)?;
    let cli_reasoning_effort = acp.provider.reasoning_effort;
    let runtime_reasoning_effort = runtime.reasoning_effort;
    let base_agent_cfg = AgentConfig {
        model: runtime.wire_model,
        system: acp.provider.system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort: None,
        max_turns: acp.max_turns,
    };
    let (tools, plugins) = build_tools_and_plugins(&runtime.plugins).await?;
    let hooks = runtime.hooks;

    let result = ox_acp::run_stdio(move |session_cwd| {
        let workdir = match session_cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => default_workdir.clone(),
        };
        let mut agent_cfg = base_agent_cfg.clone();
        agent_cfg.reasoning_effort = resolve_reasoning_effort(
            Some(&workdir),
            &agent_cfg.model,
            cli_reasoning_effort,
            runtime_reasoning_effort,
        )?;
        Ok(Agent::new(
            Arc::clone(&wire),
            Arc::clone(&tools),
            ToolContext::new(workdir),
            agent_cfg,
        )
        .with_hooks(HookRunner::new(hooks.clone())))
    })
    .await;

    shutdown_plugins(&plugins).await;
    result
}

async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, wire_model, theme, plugins) = build_chat_agent(chat).await?;
    let result = ox_tui::run_tui_with_theme(agent, wire_model, theme).await;
    shutdown_plugins(&plugins).await;
    result
}

async fn build_chat_agent(
    chat: ChatArgs,
) -> Result<(Agent, String, Theme, Vec<Arc<PluginClient>>)> {
    build_chat_agent_with_default_config(chat, resolve_default_config_path()).await
}

async fn build_chat_agent_with_default_config(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
) -> Result<(Agent, String, Theme, Vec<Arc<PluginClient>>)> {
    let workdir = resolve_workdir(chat.cwd)?;
    let user_catalog_path = default_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(|dir| dir.join("models.toml"));
    let runtime = resolve_provider_with_default(
        chat.provider.config,
        default_config_path,
        chat.provider.model.as_deref(),
        chat.provider.base_url,
        chat.provider.api_key,
    )
    .await?;
    let reasoning_effort = resolve_reasoning_effort_with_user_catalog(
        user_catalog_path.as_deref(),
        Some(&workdir),
        &runtime.wire_model,
        chat.provider.reasoning_effort,
        runtime.reasoning_effort,
    )?;
    let theme = resolve_theme(runtime.theme.as_deref())?;
    let wire = build_wire(runtime.provider)?;
    let agent_cfg = AgentConfig {
        model: runtime.wire_model.clone(),
        system: chat.provider.system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort,
        max_turns: chat.max_turns,
    };
    let tool_ctx = ToolContext::new(workdir);
    let (tools, plugins) = build_tools_and_plugins(&runtime.plugins).await?;
    let agent =
        Agent::new(wire, tools, tool_ctx, agent_cfg).with_hooks(HookRunner::new(runtime.hooks));
    Ok((agent, runtime.wire_model, theme, plugins))
}

fn resolve_reasoning_effort(
    project_root: Option<&Path>,
    model_id: &str,
    cli_effort: Option<ReasoningEffort>,
    runtime_effort: Option<ReasoningEffort>,
) -> Result<Option<ReasoningEffort>> {
    let user_path =
        ox_core::xdg::config_home().map(|dir| dir.join(CONFIG_DIR_NAME).join("models.toml"));
    resolve_reasoning_effort_with_user_catalog(
        user_path.as_deref(),
        project_root,
        model_id,
        cli_effort,
        runtime_effort,
    )
}

fn resolve_reasoning_effort_with_user_catalog(
    user_catalog_path: Option<&Path>,
    project_root: Option<&Path>,
    model_id: &str,
    cli_effort: Option<ReasoningEffort>,
    runtime_effort: Option<ReasoningEffort>,
) -> Result<Option<ReasoningEffort>> {
    let requested = cli_effort.or(runtime_effort);
    if requested.is_none() {
        return Ok(None);
    }
    let project_path = project_root.map(|root| root.join(".ox").join("models.toml"));
    let catalog = ModelCatalog::load_from(user_catalog_path, project_path.as_deref())?;
    Ok(catalog.clamp_reasoning_effort(model_id, requested))
}

fn resolve_workdir(cwd: Option<PathBuf>) -> Result<PathBuf> {
    let workdir = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    if !workdir.is_dir() {
        bail!(
            "working directory does not exist or is not a directory: {}",
            workdir.display()
        );
    }
    Ok(workdir)
}

async fn run_complete(
    wire: &dyn Wire,
    model: String,
    system: Option<String>,
    prompt: String,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<()> {
    let req = Request {
        model,
        system,
        messages: vec![Message::user(prompt)],
        tools: Vec::new(),
        max_output_tokens,
        reasoning_effort,
    };

    let mut stream = wire.stream(req).await?;
    while let Some(event) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = event? {
            let mut stdout = std::io::stdout().lock();
            write!(stdout, "{text}")?;
            stdout.flush()?;
        }
    }
    writeln!(std::io::stdout().lock())?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal command entry point forwarding resolved CLI and config state"
)]
async fn run_agent(
    wire: Arc<dyn Wire>,
    workdir: PathBuf,
    agent_cfg: AgentConfig,
    prompt: String,
    store: Option<&SessionStore>,
    session_mode: &SessionMode,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
) -> Result<()> {
    run_agent_with_io(
        wire,
        workdir,
        agent_cfg,
        prompt,
        store,
        session_mode,
        hooks,
        plugins,
        std::io::stdout(),
        std::io::stderr(),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper injecting store, hooks, plugins, and I/O streams for unit tests"
)]
async fn run_agent_with_io(
    wire: Arc<dyn Wire>,
    workdir: PathBuf,
    agent_cfg: AgentConfig,
    prompt: String,
    store: Option<&SessionStore>,
    session_mode: &SessionMode,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
    stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<()> {
    let active_session = match (store, session_mode) {
        (Some(store), mode) if *mode != SessionMode::Ephemeral => Some(prepare_session(
            store,
            mode,
            &agent_cfg.model,
            &workdir,
            &prompt,
            &mut stderr,
        )?),

        _ => None,
    };

    let (mut messages, prior_count, session_id) = match active_session {
        Some(session) => {
            let count = session.prior_messages.len();
            (session.prior_messages, count, Some(session.id))
        }

        None => (Vec::new(), 0, None),
    };
    messages.push(Message::user(prompt));

    let tool_ctx = ToolContext::new(workdir);
    let (tools, plugin_clients) = build_tools_and_plugins(&plugins).await?;
    let agent = Agent::new(wire, tools, tool_ctx, agent_cfg).with_hooks(HookRunner::new(hooks));
    let stream = agent.run(messages);
    let run_result = render_agent_stream(stream, stdout, stderr).await;
    shutdown_plugins(&plugin_clients).await;
    let final_messages = run_result?;

    if let (Some(store), Some(id)) = (store, session_id)
        && let Some(new_messages) = final_messages.get(prior_count..)
    {
        persist_new_messages(store, &id, new_messages)?;
    }

    Ok(())
}

async fn build_tools_and_plugins(
    plugins: &[PluginConfig],
) -> Result<(Arc<ToolRegistry>, Vec<Arc<PluginClient>>)> {
    let mut registry = ToolRegistry::with_defaults();
    let mut clients = Vec::with_capacity(plugins.len());
    let callback: Arc<dyn HostCallback> = Arc::new(NoopHostCallback);

    for plugin_cfg in plugins {
        let client = PluginClient::spawn(plugin_cfg, Arc::clone(&callback))
            .await
            .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name))?;
        let client = Arc::new(client);
        register_plugin_tools(&mut registry, &client);
        clients.push(client);
    }

    Ok((Arc::new(registry), clients))
}

async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    for client in clients {
        _ = client.shutdown().await;
    }
}

fn resolve_theme(theme: Option<&str>) -> Result<Theme> {
    match theme {
        Some(spec) => {
            if let Some(builtin) = Theme::by_name(spec) {
                Ok(builtin)
            } else {
                Theme::load_file(spec).with_context(|| format!("failed to load theme `{spec}`"))
            }
        }

        None => Ok(Theme::default()),
    }
}

async fn render_agent_stream(
    mut stream: ox_core::agent::AgentEventStream,
    mut stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<Vec<Message>> {
    let mut wrote_text = false;
    let mut ends_with_newline = false;
    let mut final_messages = None;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                    wrote_text = true;
                    ends_with_newline = text.ends_with('\n');
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                    ends_with_newline = true;
                }
                writeln!(stderr, "[tool] {name}")?;
            }

            AgentEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    writeln!(stderr, "[tool:error] {name}: {content}")?;
                }
            }

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                final_messages = Some(messages);
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    writeln!(stderr, "warning: max turns ({turns}) reached")?;
                }
            }

            AgentEvent::Error(err) => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                return Err(anyhow!("{err}"));
            }

            AgentEvent::ThinkingDelta(_) | AgentEvent::TurnUsage(_) => {}
        }
    }

    final_messages.context("agent stream ended unexpectedly without completing")
}

fn build_wire(provider_cfg: ProviderConfig) -> Result<Arc<dyn Wire>> {
    let wire: Arc<dyn Wire> = match provider_cfg.wire {
        ProviderWire::Anthropic => Arc::new(AnthropicWire::new(provider_cfg)?),
        ProviderWire::Google => Arc::new(GoogleWire::new(provider_cfg)?),
        ProviderWire::OpenAi => Arc::new(OpenAiWire::new(provider_cfg)?),
    };
    Ok(wire)
}

fn resolve_default_config_path() -> Option<PathBuf> {
    resolve_default_config_path_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn resolve_default_config_path_from(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    ox_core::xdg::config_home_from(xdg_config_home, home)
        .map(|dir| dir.join(CONFIG_DIR_NAME).join(CONFIG_FILENAME))
}

#[derive(Debug)]
struct ResolvedRuntime {
    provider: ProviderConfig,
    wire_model: String,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
    theme: Option<String>,
}

async fn resolve_provider(
    config_path: Option<PathBuf>,
    model_arg: Option<&str>,
    base_url: Option<String>,
    api_key: Option<String>,
) -> Result<ResolvedRuntime> {
    resolve_provider_with_default(
        config_path,
        resolve_default_config_path(),
        model_arg,
        base_url,
        api_key,
    )
    .await
}

enum ConfigSource {
    File(PathBuf),
    Dir(PathBuf),
}

fn resolve_config_source(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> Option<ConfigSource> {
    match config_path {
        Some(path) => Some(ConfigSource::File(path)),

        None => match default_config_path {
            Some(path) if std::fs::symlink_metadata(&path).is_ok() => {
                Some(ConfigSource::File(path))
            }

            Some(path) => path
                .parent()
                .filter(|dir| dir.is_dir())
                .map(|dir| ConfigSource::Dir(dir.to_path_buf())),

            None => None,
        },
    }
}

async fn resolve_provider_with_default(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    model_arg: Option<&str>,
    base_url: Option<String>,
    api_key: Option<String>,
) -> Result<ResolvedRuntime> {
    if let Some(source) = resolve_config_source(config_path, default_config_path) {
        let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
        let path = match &source {
            ConfigSource::File(path) | ConfigSource::Dir(path) => path.clone(),
        };
        let loaded = tokio::task::spawn_blocking(move || match source {
            ConfigSource::File(file) => Config::load_from_file(&file),
            ConfigSource::Dir(dir) => Config::load_from_dir(&dir),
        })
        .await
        .context("config loader task panicked")?
        .with_context(|| format!("failed to read config {}", path.display()))?;

        if !is_dir_fallback
            || !loaded.sources.is_empty()
            || !loaded.package_roots.is_empty()
            || !loaded.themes.is_empty()
        {
            let resolved_theme = loaded.config.theme.as_deref().map(|theme| {
                loaded
                    .resolve_theme(theme)
                    .map_or_else(|| theme.to_owned(), |p| p.display().to_string())
            });
            let cfg = loaded.config;

            let model_key = match model_arg {
                Some(name) => name,

                None => cfg.default_model.as_deref().with_context(|| {
                    format!(
                        "no --model specified and no default_model set in {}",
                        path.display()
                    )
                })?,
            };

            let model_cfg = cfg
                .models
                .get(model_key)
                .with_context(|| format!("model `{model_key}` not found in {}", path.display()))?;
            let mut provider_cfg = cfg
                .providers
                .get(&model_cfg.provider)
                .with_context(|| {
                    format!(
                        "provider `{}` not found in {}",
                        model_cfg.provider,
                        path.display()
                    )
                })?
                .clone();

            if let Some(url) = base_url {
                provider_cfg.base_url = Some(url);
            }
            let has_config_credentials = provider_cfg.api_key.is_some()
                || provider_cfg.api_key_file.is_some()
                || provider_cfg.auth_command.is_some();
            if !has_config_credentials && let Some(key) = api_key {
                provider_cfg.api_key = Some(key);
            }

            return Ok(ResolvedRuntime {
                provider: provider_cfg,
                wire_model: model_cfg.model.clone(),
                max_output_tokens: model_cfg.max_output_tokens,
                reasoning_effort: model_cfg.reasoning_effort,
                hooks: cfg.hooks,
                plugins: cfg.plugins,
                theme: resolved_theme,
            });
        }
    }

    let model = model_arg
        .context("pass --model <id>, --config <path>, or configure ~/.config/ox/config.toml with default_model")?
        .to_owned();

    Ok(ResolvedRuntime {
        provider: ProviderConfig {
            wire: ProviderWire::Google,
            base_url,
            api_key,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        },
        wire_model: model,
        max_output_tokens: None,
        reasoning_effort: None,
        hooks: Vec::new(),
        plugins: Vec::new(),
        theme: None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use clap::Parser as _;
    use futures_util::stream;
    use indoc::indoc;
    use tempfile::{NamedTempFile, TempDir};

    use ox_core::agent::{AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_TURNS};
    use ox_core::client::{
        ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire,
    };
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
    use ox_core::plugin::PluginConfig;
    use ox_core::session::SessionStore;
    use ox_tui::Theme;

    use super::{
        ChatArgs, Cli, Command, ProviderArgs, SessionsCommand,
        build_chat_agent_with_default_config, build_wire, open_session_store, render_agent_stream,
        resolve_default_config_path_from, resolve_provider, resolve_provider_with_default,
        resolve_reasoning_effort_with_user_catalog, resolve_session_mode, resolve_theme,
        resolve_workdir, run_agent_with_io, run_sessions_command,
    };
    use crate::sessions::SessionMode;

    struct ScriptedWire {
        requests: Mutex<Vec<Request>>,
        responses: Mutex<VecDeque<Vec<ResponseEvent>>>,
    }

    impl ScriptedWire {
        fn new(responses: Vec<Vec<ResponseEvent>>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn recorded_requests(&self) -> Vec<Request> {
            self.requests.lock().expect("lock requests").clone()
        }
    }

    #[async_trait]
    impl Wire for ScriptedWire {
        async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
            self.requests.lock().expect("lock requests").push(req);
            let events = self
                .responses
                .lock()
                .expect("lock responses")
                .pop_front()
                .expect("scripted response available");
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
        }
    }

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
            Some(Command::Run {
                common,
                cwd,
                max_turns,
                session,
                continue_session,
                no_session,
                session_db,
            }) => {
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
            }

            other => panic!("expected Run command, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi"]).expect("parse default ox run");
        assert!(matches!(
            cli.command,
            Some(Command::Run {
                max_turns: DEFAULT_MAX_TURNS,
                cwd: None,
                session: None,
                continue_session: false,
                no_session: false,
                session_db: None,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--continue"])
            .expect("parse ox run --continue");
        assert!(matches!(
            cli.command,
            Some(Command::Run {
                continue_session: true,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi", "--no-session"])
            .expect("parse ox run --no-session");
        assert!(matches!(
            cli.command,
            Some(Command::Run {
                no_session: true,
                ..
            })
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
    fn open_session_store_handles_ephemeral_and_persistent_modes() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");

        assert!(
            open_session_store(&SessionMode::Ephemeral, Some(db_path.clone()))
                .expect("ephemeral mode should succeed")
                .is_none()
        );
        assert!(!db_path.exists());

        let store = open_session_store(&SessionMode::New, Some(db_path.clone()))
            .expect("persistent mode should open store");
        assert!(store.is_some());
        assert!(db_path.exists());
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

    #[test]
    fn resolve_session_mode_selects_expected_variant() {
        assert_eq!(
            resolve_session_mode(None, false, true),
            SessionMode::Ephemeral
        );
        assert_eq!(
            resolve_session_mode(None, true, false),
            SessionMode::Continue
        );
        assert_eq!(
            resolve_session_mode(Some("s1".into()), false, false),
            SessionMode::Resume("s1".into())
        );
        assert_eq!(resolve_session_mode(None, false, false), SessionMode::New);
    }

    #[tokio::test]
    async fn build_chat_agent_constructs_agent_and_validates_args() {
        let (_agent, model, theme, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: Some("gemini-4-hydrogen".into()),
                    system: Some("be concise".into()),
                    base_url: None,
                    api_key: Some("test-key".into()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
            },
            None,
        )
        .await
        .expect("build_chat_agent should succeed");
        assert_eq!(model, "gemini-4-hydrogen");
        assert_eq!(theme, Theme::default());
        assert!(plugins.is_empty());

        let cfg_file = NamedTempFile::new().expect("create temp config");
        let cfg_toml = indoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
        "#};
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        let (_agent, model, theme, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    model: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
            },
            None,
        )
        .await
        .expect("build_chat_agent with config should succeed");
        assert_eq!(model, "gemini-4-hydrogen");
        assert_eq!(
            theme,
            Theme::by_name("catppuccin-mocha").expect("builtin theme")
        );
        assert!(plugins.is_empty());

        let err = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
            },
            None,
        )
        .await
        .err()
        .expect("missing model should fail");
        assert!(err.to_string().contains("pass --model"));
    }

    #[test]
    fn resolve_workdir_validates_directory() {
        let dir = resolve_workdir(None).expect("default cwd should resolve");
        assert!(dir.is_dir());

        let err = resolve_workdir(Some(PathBuf::from("/nonexistent/ox-workdir")))
            .expect_err("nonexistent directory must fail");
        assert!(err.to_string().contains("does not exist"));
    }

    #[tokio::test]
    async fn run_agent_with_io_persists_resumes_and_respects_ephemeral_mode() {
        let dir = TempDir::new().expect("create temp dir");
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let wire = Arc::new(ScriptedWire::new(vec![
            vec![
                ResponseEvent::TextDelta("First answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ResponseEvent::TextDelta("Second answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ResponseEvent::TextDelta("Ephemeral answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ]));
        let cfg = AgentConfig::new("gemini-4-hydrogen");

        // Turn 1: create a new session and persist user + assistant messages
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            Arc::clone(&wire) as Arc<dyn Wire>,
            dir.path().to_path_buf(),
            cfg.clone(),
            "hello".into(),
            Some(&store),
            &SessionMode::New,
            Vec::new(),
            Vec::new(),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("first run should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "First answer\n");

        let sessions = store.list_sessions().expect("list sessions");
        assert_eq!(sessions.len(), 1);
        let session_id = sessions[0].id.clone();
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] created {session_id}\n")
        );
        let stored = store.load_messages(&session_id).expect("load messages");
        assert_eq!(stored.len(), 2);

        // Turn 2: resume the session and verify prior history is sent and only new messages append
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            Arc::clone(&wire) as Arc<dyn Wire>,
            dir.path().to_path_buf(),
            cfg.clone(),
            "follow up".into(),
            Some(&store),
            &SessionMode::Resume(session_id.clone()),
            Vec::new(),
            Vec::new(),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("resumed run should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "Second answer\n");
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] resumed {session_id}\n")
        );

        let recorded = wire.recorded_requests();
        assert_eq!(recorded[0].messages.len(), 1);
        assert_eq!(recorded[1].messages.len(), 3);
        let stored = store.load_messages(&session_id).expect("load messages");
        assert_eq!(stored.len(), 4);

        // Turn 3: ephemeral mode writes nothing to the store
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            Arc::clone(&wire) as Arc<dyn Wire>,
            dir.path().to_path_buf(),
            cfg,
            "throwaway".into(),
            None,
            &SessionMode::Ephemeral,
            Vec::new(),
            Vec::new(),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("ephemeral run should succeed");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Ephemeral answer\n"
        );
        assert_eq!(stderr, b"");
        assert_eq!(store.list_sessions().expect("list sessions").len(), 1);
    }

    #[tokio::test]
    async fn run_agent_with_io_wires_hooks_and_plugins() {
        let dir = TempDir::new().expect("create temp dir");
        let hook_marker = dir.path().join("hook-fired");
        let shutdown_marker = dir.path().join("plugin-shutdown");

        let plugin_script = format!(
            indoc! {r#"
                while IFS= read -r line; do
                    case "$line" in
                        *'"method":"initialize"'*)
                            printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"demo","version":"0.1.0","tools":[{{"name":"echo_plugin","description":"Echo text","input_schema":{{"type":"object"}}}}]}}}}\n'
                            ;;
                        *'"method":"tool/call"'*)
                            printf '{{"jsonrpc":"2.0","id":2,"result":{{"content":"from-plugin","is_error":false}}}}\n'
                            ;;
                        *'"method":"shutdown"'*)
                            touch '{}'
                            printf '{{"jsonrpc":"2.0","id":3,"result":{{}}}}\n'
                            exit 0
                            ;;
                    esac
                done
            "#},
            shutdown_marker.display()
        );

        let hooks = vec![HookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("echo_plugin".into()),
            command: vec![
                "sh".into(),
                "-c".into(),
                format!("touch '{}'", hook_marker.display()),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }];
        let plugins = vec![PluginConfig {
            name: "demo".into(),
            command: vec!["sh".into(), "-c".into(), plugin_script],
            timeout_ms: Some(5_000),
            env: BTreeMap::new(),
        }];

        let wire = Arc::new(ScriptedWire::new(vec![
            vec![
                ResponseEvent::ToolCall {
                    id: "call-1".into(),
                    name: "echo_plugin".into(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ],
            vec![
                ResponseEvent::TextDelta("Plugin done".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ]));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            Arc::clone(&wire) as Arc<dyn Wire>,
            dir.path().to_path_buf(),
            AgentConfig::new("gemini-4-hydrogen"),
            "run plugin".into(),
            None,
            &SessionMode::Ephemeral,
            hooks,
            plugins,
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("agent run with hooks and plugins should succeed");

        assert_eq!(String::from_utf8(stdout).expect("utf8"), "Plugin done\n");
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            "[tool] echo_plugin\n"
        );
        assert!(hook_marker.exists(), "PreToolUse hook should have fired");
        assert!(
            shutdown_marker.exists(),
            "plugin should have received shutdown on exit"
        );
    }

    #[test]
    fn resolve_theme_loads_builtin_file_and_rejects_invalid() {
        assert_eq!(
            resolve_theme(None).expect("default theme"),
            Theme::default()
        );
        assert_eq!(
            resolve_theme(Some("catppuccin-mocha")).expect("builtin theme"),
            Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha")
        );

        let file = NamedTempFile::new().expect("create temp theme file");
        std::fs::write(
            file.path(),
            indoc! {r#"
                base = "catppuccin-latte"
                border = { fg = "cyan" }
            "#},
        )
        .expect("write theme file");
        let loaded =
            resolve_theme(Some(file.path().to_str().expect("utf8 path"))).expect("file theme");
        assert_ne!(loaded, Theme::default());

        let err = resolve_theme(Some("/nonexistent/ox-theme.toml"))
            .expect_err("missing theme file must fail");
        assert!(err.to_string().contains("failed to load theme"));
    }

    #[tokio::test]
    async fn render_agent_stream_formats_text_tools_and_max_turns() {
        let events = vec![
            AgentEvent::ThinkingDelta("plan".into()),
            AgentEvent::TextDelta("Working".into()),
            AgentEvent::TextDelta(String::new()),
            AgentEvent::ToolCallStart {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            AgentEvent::ToolCallStart {
                id: "c2".into(),
                name: "edit".into(),
                arguments: serde_json::json!({}),
            },
            AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "edit".into(),
                content: "boom".into(),
                is_error: true,
            },
            AgentEvent::TurnUsage(Usage::default()),
            AgentEvent::TextDelta("Done".into()),
            AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(Box::pin(stream::iter(events)), &mut stdout, &mut stderr)
            .await
            .expect("render should succeed");

        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            indoc::indoc! {"
                Working
                Done
            "}
        );
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            indoc::indoc! {"
                [tool] read
                [tool] edit
                [tool:error] edit: boom
                warning: max turns (2) reached
            "}
        );
    }

    #[tokio::test]
    async fn render_agent_stream_handles_error_and_unexpected_close() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("partial".into()),
                AgentEvent::Error("wire failed".into()),
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("error event must fail");
        assert_eq!(err.to_string(), "wire failed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "partial\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![AgentEvent::TextDelta("hi\n".into())])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("stream closing without Done must fail");
        assert!(err.to_string().contains("ended unexpectedly"));
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "hi\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("ok\n".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                },
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("completed stream should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "ok\n");
        assert_eq!(stderr, b"");
    }

    #[test]
    fn build_wire_constructs_all_provider_wires() {
        for wire in [
            ProviderWire::Anthropic,
            ProviderWire::Google,
            ProviderWire::OpenAi,
        ] {
            let cfg = ProviderConfig {
                wire,
                base_url: None,
                api_key: None,
                api_key_file: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            };
            build_wire(cfg).expect("wire should construct");
        }
    }

    #[test]
    fn resolve_default_config_path_from_follows_xdg_precedence() {
        assert_eq!(
            resolve_default_config_path_from(
                Some(OsStr::new("/xdg/config")),
                Some(OsStr::new("/home/user")),
            ),
            Some(PathBuf::from("/xdg/config/ox/config.toml"))
        );

        assert_eq!(
            resolve_default_config_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config/ox/config.toml"))
        );

        assert_eq!(
            resolve_default_config_path_from(None, Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config/ox/config.toml"))
        );

        assert_eq!(
            resolve_default_config_path_from(None, Some(OsStr::new(""))),
            None
        );
        assert_eq!(resolve_default_config_path_from(None, None), None);
    }

    #[tokio::test]
    async fn resolve_provider_loads_config_and_applies_overrides() {
        let file = NamedTempFile::new().expect("create temp config");
        let toml = indoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "from-config"

            [providers.google]
            wire = "google"
            base_url = "https://default.invalid"

            [models.claude]
            provider = "anthropic"
            model = "claude-sonnet-5-5"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
            max_output_tokens = 2048

            [models.orphan]
            provider = "missing-provider"
            model = "x"

            [[hooks]]
            event = "PreToolUse"
            matcher = "bash"
            command = ["sh", "-c", "exit 0"]

            [[plugins]]
            name = "demo"
            command = ["sh", "-c", "exit 0"]
        "#};
        tokio::fs::write(file.path(), toml)
            .await
            .expect("write config");

        // Uses default_model, overrides base_url, and applies fallback api_key when config has none
        let runtime = resolve_provider(
            Some(file.path().to_path_buf()),
            None,
            Some("https://override.invalid".into()),
            Some("cli-key".into()),
        )
        .await
        .expect("resolve default model");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.provider.base_url.as_deref(),
            Some("https://override.invalid")
        );
        assert_eq!(runtime.provider.api_key.as_deref(), Some("cli-key"));
        assert_eq!(runtime.wire_model, "gemini-4-hydrogen");
        assert_eq!(runtime.max_output_tokens, Some(2048));
        assert_eq!(runtime.reasoning_effort, None);
        assert_eq!(runtime.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(runtime.hooks.len(), 1);
        assert_eq!(runtime.plugins.len(), 1);

        // Explicit model with existing config credentials does not get overwritten by cli api_key
        let runtime = resolve_provider(
            Some(file.path().to_path_buf()),
            Some("claude"),
            None,
            Some("cli-key".into()),
        )
        .await
        .expect("resolve explicit model");
        assert_eq!(runtime.provider.wire, ProviderWire::Anthropic);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("from-config"));
        assert_eq!(runtime.wire_model, "claude-sonnet-5-5");
        assert_eq!(runtime.max_output_tokens, None);
        assert_eq!(runtime.reasoning_effort, None);

        // Unknown model and unknown provider return descriptive errors.
        let err = resolve_provider(Some(file.path().to_path_buf()), Some("unknown"), None, None)
            .await
            .expect_err("unknown model must fail");
        assert!(err.to_string().contains("model `unknown` not found"));

        let err = resolve_provider(Some(file.path().to_path_buf()), Some("orphan"), None, None)
            .await
            .expect_err("unknown provider must fail");
        assert!(
            err.to_string()
                .contains("provider `missing-provider` not found")
        );

        // Missing config file fails with context.
        let err = resolve_provider(
            Some(PathBuf::from("/nonexistent/ox-config.toml")),
            None,
            None,
            None,
        )
        .await
        .expect_err("missing config file must fail");
        assert!(err.to_string().contains("failed to read config"));

        // Config without default_model fails when --model is omitted.
        let no_default = NamedTempFile::new().expect("create temp config");
        tokio::fs::write(no_default.path(), "")
            .await
            .expect("write empty config");
        let err = resolve_provider(Some(no_default.path().to_path_buf()), None, None, None)
            .await
            .expect_err("missing default_model must fail");
        assert!(err.to_string().contains("no default_model set"));
    }

    #[tokio::test]
    async fn resolve_provider_without_config_uses_google_and_requires_model() {
        let runtime = resolve_provider_with_default(
            None,
            None,
            Some("gemini-4-hydrogen"),
            Some("https://example.invalid".into()),
            Some("key".into()),
        )
        .await
        .expect("resolve without config");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.provider.base_url.as_deref(),
            Some("https://example.invalid")
        );
        assert_eq!(runtime.provider.api_key.as_deref(), Some("key"));
        assert_eq!(runtime.wire_model, "gemini-4-hydrogen");
        assert_eq!(runtime.max_output_tokens, None);
        assert_eq!(runtime.reasoning_effort, None);
        assert_eq!(runtime.hooks, []);
        assert_eq!(runtime.plugins, []);
        assert_eq!(runtime.theme, None);

        let err = resolve_provider_with_default(None, None, None, None, None)
            .await
            .expect_err("missing model without config must fail");
        assert!(err.to_string().contains("pass --model"));
    }

    #[tokio::test]
    async fn resolve_provider_with_default_discovers_or_falls_back() {
        let default_file = NamedTempFile::new().expect("create default config");
        let default_toml = indoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "default-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
        "#};
        tokio::fs::write(default_file.path(), default_toml)
            .await
            .expect("write default config");

        let explicit_file = NamedTempFile::new().expect("create explicit config");
        let explicit_toml = indoc! {r#"
            default_model = "smart"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "explicit-key"

            [models.smart]
            provider = "anthropic"
            model = "claude-sonnet-5-5"
        "#};
        tokio::fs::write(explicit_file.path(), explicit_toml)
            .await
            .expect("write explicit config");

        // Auto-discovers default config when no explicit path is passed
        let runtime = resolve_provider_with_default(
            None,
            Some(default_file.path().to_path_buf()),
            None,
            None,
            None,
        )
        .await
        .expect("auto-discover default config");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("default-key"));
        assert_eq!(runtime.wire_model, "gemini-4-hydrogen");

        // Explicit config takes precedence over default config
        let runtime = resolve_provider_with_default(
            Some(explicit_file.path().to_path_buf()),
            Some(default_file.path().to_path_buf()),
            None,
            None,
            None,
        )
        .await
        .expect("explicit config overrides default");
        assert_eq!(runtime.provider.wire, ProviderWire::Anthropic);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("explicit-key"));
        assert_eq!(runtime.wire_model, "claude-sonnet-5-5");

        // Missing explicit config returns an error even when default config exists
        let err = resolve_provider_with_default(
            Some(PathBuf::from("/nonexistent/explicit-ox.toml")),
            Some(default_file.path().to_path_buf()),
            None,
            None,
            None,
        )
        .await
        .expect_err("missing explicit config must fail");
        assert!(err.to_string().contains("failed to read config"));

        // Missing default config falls back to built-in defaults
        let runtime = resolve_provider_with_default(
            None,
            Some(PathBuf::from("/nonexistent/default-ox.toml")),
            Some("gpt-6.2"),
            None,
            Some("cli-key".into()),
        )
        .await
        .expect("missing default config falls back to built-in defaults");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("cli-key"));
        assert_eq!(runtime.wire_model, "gpt-6.2");
    }

    #[test]
    fn resolve_reasoning_effort_clamps_against_project_catalog_overrides() {
        let dir = TempDir::new().expect("tempdir");
        let project_ox = dir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        std::fs::write(
            project_ox.join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "my-local-model"
                provider_wire = "openai"
                context_window = 32768
                max_output_tokens = 4096
                supports_reasoning = false

                [[models]]
                id = "my-bounded-model"
                provider_wire = "openai"
                context_window = 128000
                max_output_tokens = 16384
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]
            "#},
        )
        .expect("write project models.toml");

        assert_eq!(
            resolve_reasoning_effort_with_user_catalog(
                None,
                Some(dir.path()),
                "my-local-model",
                None,
                None,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            resolve_reasoning_effort_with_user_catalog(
                None,
                Some(dir.path()),
                "my-local-model",
                Some(ReasoningEffort::High),
                None,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            resolve_reasoning_effort_with_user_catalog(
                None,
                Some(dir.path()),
                "my-bounded-model",
                Some(ReasoningEffort::Xhigh),
                Some(ReasoningEffort::Low),
            )
            .unwrap(),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            resolve_reasoning_effort_with_user_catalog(
                None,
                Some(dir.path()),
                "my-bounded-model",
                None,
                Some(ReasoningEffort::Medium),
            )
            .unwrap(),
            Some(ReasoningEffort::Medium)
        );
    }

    #[tokio::test]
    async fn resolve_provider_with_default_loads_dir_only_config_root() {
        let dir_only = tempfile::tempdir().expect("create dir-only config root");
        let root = dir_only.path();
        tokio::fs::create_dir_all(root.join("config.d"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(root.join("providers"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(root.join("models"))
            .await
            .unwrap();
        tokio::fs::write(
            root.join("config.d/01-main.toml"),
            "default_model = \"dir\"\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("providers/openai.toml"),
            indoc! {r#"
                wire = "openai"
                api_key = "dir-key"
            "#},
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("models/dir.toml"),
            indoc! {r#"
                provider = "openai"
                model = "gpt-dir"
            "#},
        )
        .await
        .unwrap();

        let runtime =
            resolve_provider_with_default(None, Some(root.join("config.toml")), None, None, None)
                .await
                .expect("load directory-only default config root");
        assert_eq!(runtime.provider.wire, ProviderWire::OpenAi);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("dir-key"));
        assert_eq!(runtime.wire_model, "gpt-dir");
    }
}
