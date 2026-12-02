//! CLI argument parsing, command dispatch, and I/O wiring for `oxide-code`.

mod mcp;
mod sessions;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{IsTerminal as _, Write as _};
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
use ox_core::config::{
    Config, LoadedConfig, ProviderConfig, ProviderWire, StatusLineConfig, TuiConfigPatch,
};
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::message::Message;
use ox_core::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginConfig, register_plugin_tools,
};
use ox_core::prompt::SystemPromptBuilder;
use ox_core::session::SessionStore;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};
use ox_tui::{App, Theme, resolve_tui_config};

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
    /// Named profile from `[profiles]` in the configuration file.
    #[arg(long)]
    profile: Option<String>,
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
    /// Trust the working directory (enables project-local skills, memory, models, and prompts).
    #[arg(long)]
    trust: bool,
}

/// Headless agent execution flags.
#[derive(Debug, Args)]
struct RunArgs {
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
    /// Trust the working directory (enables project-local skills, memory, models, and prompts).
    #[arg(long)]
    trust: bool,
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

async fn run_headless(args: RunArgs) -> Result<()> {
    let workdir = resolve_workdir(args.cwd)?;
    let session_mode = resolve_session_mode(args.session, args.continue_session, args.no_session);
    let store = open_session_store(&session_mode, args.session_db)?;
    let trust_decision = resolve_workspace_trust(&workdir, args.trust, false);
    let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
    let runtime = resolve_provider(ProviderLookup {
        config_path: args.common.provider.config,
        default_config_path: None,
        project_root,
        model_arg: args.common.provider.model.as_deref(),
        profile_arg: args.common.provider.profile.as_deref(),
        base_url: args.common.provider.base_url,
        api_key: args.common.provider.api_key,
    })
    .await?;
    let wire = build_wire(runtime.provider)?;
    let skills = discover_skills(&workdir, trust_decision);
    let system = build_system_prompt(
        args.common.provider.system.as_deref(),
        &workdir,
        &runtime.memory,
        &skills,
        trust_decision,
    )?;
    let reasoning_effort = resolve_reasoning_effort(
        project_root,
        &runtime.wire_model,
        args.common.provider.reasoning_effort,
        runtime.reasoning_effort,
    )?;
    let agent_cfg = AgentConfig {
        model: runtime.wire_model,
        system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort,
        max_turns: args.max_turns,
    };
    run_agent(AgentRunParams {
        wire,
        workdir,
        agent_cfg,
        prompt: args.common.prompt,
        store: store.as_ref(),
        session_mode: &session_mode,
        hooks: runtime.hooks,
        plugins: runtime.plugins,
        skills,
    })
    .await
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
    let default_trust = resolve_workspace_trust(&default_workdir, acp.trust, false);
    let default_project_root =
        (default_trust == TrustDecision::Allowed).then_some(default_workdir.as_path());
    let runtime = resolve_provider(ProviderLookup {
        config_path: acp.provider.config,
        default_config_path: None,
        project_root: default_project_root,
        model_arg: acp.provider.model.as_deref(),
        profile_arg: acp.provider.profile.as_deref(),
        base_url: acp.provider.base_url,
        api_key: acp.provider.api_key,
    })
    .await?;
    let wire = build_wire(runtime.provider)?;
    let hook_runner = HookRunner::new(runtime.hooks);
    let plugins = spawn_plugins(&runtime.plugins).await?;
    let shared_plugins = plugins.clone();
    let explicit_system = acp.provider.system;
    let memory_cfg = runtime.memory;
    let wire_model = runtime.wire_model;
    let max_output_tokens = runtime.max_output_tokens;
    let cli_reasoning_effort = acp.provider.reasoning_effort;
    let runtime_reasoning_effort = runtime.reasoning_effort;
    let max_turns = acp.max_turns;
    let trust_flag = acp.trust;

    let result = ox_acp::run_stdio(move |session_cwd| {
        let workdir = match session_cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => default_workdir.clone(),
        };
        let trust_decision = resolve_workspace_trust(&workdir, trust_flag, false);
        let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
        let skills = discover_skills(&workdir, trust_decision);
        let tools = build_tool_registry(
            &shared_plugins,
            &skills,
            &wire,
            &wire_model,
            max_turns,
            &hook_runner,
        );
        let system = build_system_prompt(
            explicit_system.as_deref(),
            &workdir,
            &memory_cfg,
            &skills,
            trust_decision,
        )?;
        let reasoning_effort = resolve_reasoning_effort(
            project_root,
            &wire_model,
            cli_reasoning_effort,
            runtime_reasoning_effort,
        )?;
        let agent_cfg = AgentConfig {
            model: wire_model.clone(),
            system,
            max_output_tokens,
            reasoning_effort,
            max_turns,
        };
        Ok(Agent::new(
            Arc::clone(&wire),
            tools,
            ToolContext::new(workdir),
            agent_cfg,
        )
        .with_hooks(hook_runner.clone())
        .with_skills(skills))
    })
    .await;

    shutdown_plugins(&plugins).await;
    result
}

async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, app, plugins) = build_chat_agent(chat).await?;
    let result = ox_tui::run_tui_with_app(agent, app).await;
    shutdown_plugins(&plugins).await;
    result
}

async fn build_chat_agent(chat: ChatArgs) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    build_chat_agent_with_default_config(chat, resolve_default_config_path(), true).await
}

async fn build_chat_agent_with_default_config(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    let workdir = resolve_workdir(chat.cwd)?;
    let trust_decision = resolve_workspace_trust(&workdir, chat.trust, interactive);
    let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
    let user_catalog_path = default_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(|dir| dir.join("models.toml"));
    let runtime = resolve_provider_with_default(ProviderLookup {
        config_path: chat.provider.config,
        default_config_path,
        project_root,
        model_arg: chat.provider.model.as_deref(),
        profile_arg: chat.provider.profile.as_deref(),
        base_url: chat.provider.base_url,
        api_key: chat.provider.api_key,
    })
    .await?;
    let reasoning_effort = resolve_reasoning_effort_with_user_catalog(
        user_catalog_path.as_deref(),
        project_root,
        &runtime.wire_model,
        chat.provider.reasoning_effort,
        runtime.reasoning_effort,
    )?;
    let theme = resolve_theme(runtime.theme.as_deref())?;
    let tui_config = resolve_tui_config(theme.tui_overrides(), &runtime.tui);
    let wire = build_wire(runtime.provider)?;
    let skills = discover_skills(&workdir, trust_decision);
    let system = build_system_prompt(
        chat.provider.system.as_deref(),
        &workdir,
        &runtime.memory,
        &skills,
        trust_decision,
    )?;
    let agent_cfg = AgentConfig {
        model: runtime.wire_model.clone(),
        system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort,
        max_turns: chat.max_turns,
    };
    let hook_runner = HookRunner::new(runtime.hooks);
    let (tools, plugins) = build_tools_and_plugins(
        &runtime.plugins,
        &skills,
        &wire,
        &runtime.wire_model,
        chat.max_turns,
        &hook_runner,
    )
    .await?;
    let mut app = App::new(&runtime.wire_model)
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_cwd(workdir.display().to_string())
        .with_statusline(runtime.statusline)
        .with_skills(&skills);
    if let Some(name) = runtime.model_display_name {
        app = app.with_model_display_name(name);
    }
    if let Some(window) = runtime.context_window {
        app = app.with_context_window(window);
    }
    let tool_ctx = ToolContext::new(workdir);
    let agent = Agent::new(wire, tools, tool_ctx, agent_cfg)
        .with_hooks(hook_runner)
        .with_skills(skills);
    Ok((agent, app, plugins))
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

struct AgentRunParams<'a> {
    wire: Arc<dyn Wire>,
    workdir: PathBuf,
    agent_cfg: AgentConfig,
    prompt: String,
    store: Option<&'a SessionStore>,
    session_mode: &'a SessionMode,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
    skills: Arc<SkillRegistry>,
}

async fn run_agent(params: AgentRunParams<'_>) -> Result<()> {
    run_agent_with_io(params, std::io::stdout(), std::io::stderr()).await
}

async fn run_agent_with_io(
    params: AgentRunParams<'_>,
    stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<()> {
    let AgentRunParams {
        wire,
        workdir,
        agent_cfg,
        prompt,
        store,
        session_mode,
        hooks,
        plugins,
        skills,
    } = params;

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
    let hook_runner = HookRunner::new(hooks);
    let (tools, plugin_clients) = build_tools_and_plugins(
        &plugins,
        &skills,
        &wire,
        &agent_cfg.model,
        agent_cfg.max_turns,
        &hook_runner,
    )
    .await?;
    let agent = Agent::new(wire, tools, tool_ctx, agent_cfg)
        .with_hooks(hook_runner)
        .with_skills(skills);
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

async fn spawn_plugins(plugins: &[PluginConfig]) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());
    let callback: Arc<dyn HostCallback> = Arc::new(NoopHostCallback);

    for plugin_cfg in plugins {
        let client = PluginClient::spawn(plugin_cfg, Arc::clone(&callback))
            .await
            .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name))?;
        clients.push(Arc::new(client));
    }

    Ok(clients)
}

fn build_tool_registry(
    plugins: &[Arc<PluginClient>],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: &HookRunner,
) -> Arc<ToolRegistry> {
    let mut base_registry = ToolRegistry::with_defaults();
    for client in plugins {
        register_plugin_tools(&mut base_registry, client);
    }

    if !skills.is_empty() {
        base_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(skills))));
    }

    let base_tools = Arc::new(base_registry);
    let spawner = AgentSpawner::new(Arc::clone(wire), Arc::clone(&base_tools), wire_model)
        .with_max_turns(max_turns)
        .with_hooks(hooks.clone());

    let mut root_registry = ToolRegistry::new();
    for spec in base_tools.specs() {
        if let Some(tool) = base_tools.get(&spec.name) {
            root_registry.register(tool);
        }
    }
    root_registry.register(Arc::new(InvokeSubagentTool::new(spawner)));

    Arc::new(root_registry)
}

async fn build_tools_and_plugins(
    plugins: &[PluginConfig],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: &HookRunner,
) -> Result<(Arc<ToolRegistry>, Vec<Arc<PluginClient>>)> {
    let clients = spawn_plugins(plugins).await?;
    let tools = build_tool_registry(&clients, skills, wire, wire_model, max_turns, hooks);
    Ok((tools, clients))
}

fn resolve_workspace_trust(workdir: &Path, trust_flag: bool, interactive: bool) -> TrustDecision {
    if trust_flag {
        return TrustDecision::Allowed;
    }

    let Ok(mut store) = TrustStore::load_default() else {
        return TrustDecision::Untrusted;
    };

    let should_prompt =
        interactive && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    resolve_workspace_trust_in_store(
        &mut store,
        workdir,
        should_prompt,
        std::io::stdin().lock(),
        std::io::stderr().lock(),
    )
}

fn resolve_workspace_trust_in_store(
    store: &mut TrustStore,
    workdir: &Path,
    prompt_user: bool,
    mut reader: impl std::io::BufRead,
    mut writer: impl std::io::Write,
) -> TrustDecision {
    if matches!(store.gate_project(workdir), Ok(TrustDecision::Allowed)) {
        return TrustDecision::Allowed;
    }

    if prompt_user {
        _ = write!(
            writer,
            "Trust workspace {} to load project-local skills and prompt overrides? [y/N] ",
            workdir.display()
        );
        _ = writer.flush();
        let mut response = String::new();
        if reader.read_line(&mut response).is_ok() {
            let trimmed = response.trim();
            if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
                if store.trust(workdir).is_ok() {
                    _ = store.save();
                }
                return TrustDecision::Allowed;
            }
        }
    }

    TrustDecision::Untrusted
}

fn discover_skills(workdir: &Path, trust: TrustDecision) -> Arc<SkillRegistry> {
    let roots = match trust {
        TrustDecision::Allowed => SkillRegistry::default_roots(workdir),
        TrustDecision::Untrusted => SkillRegistry::default_roots(workdir)
            .into_iter()
            .filter(|root| !root.starts_with(workdir))
            .collect(),
    };
    Arc::new(SkillRegistry::discover(&roots))
}

fn build_system_prompt(
    explicit_system: Option<&str>,
    workdir: &Path,
    memory_cfg: &MemoryConfig,
    skills: &SkillRegistry,
    trust: TrustDecision,
) -> Result<Option<String>> {
    let mut builder = SystemPromptBuilder::new();

    if let Some(instructions) = explicit_system
        && !instructions.trim().is_empty()
    {
        builder = builder.with_section("instructions", instructions);
    }

    if let Ok(store) = MemoryStore::resolve(workdir, memory_cfg)
        && (trust == TrustDecision::Allowed || !store.dir().starts_with(workdir))
        && let Some(memory) = store.prompt_section()
    {
        builder = builder.with_section("memory", memory);
    }

    if let Some(skill_index) = skills.prompt_index() {
        builder = builder.with_section("skills", skill_index);
    }

    if trust == TrustDecision::Allowed {
        builder.apply_overrides_from_dir(workdir.join(".ox").join("prompts"))?;
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rendered))
    }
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
    model_display_name: Option<String>,
    max_output_tokens: Option<u32>,
    context_window: Option<u64>,
    reasoning_effort: Option<ReasoningEffort>,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
    theme: Option<String>,
    memory: MemoryConfig,
    statusline: StatusLineConfig,
    tui: TuiConfigPatch,
}

#[derive(Default)]
struct ProviderLookup<'a> {
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    project_root: Option<&'a Path>,
    model_arg: Option<&'a str>,
    profile_arg: Option<&'a str>,
    base_url: Option<String>,
    api_key: Option<String>,
}

async fn resolve_provider(mut lookup: ProviderLookup<'_>) -> Result<ResolvedRuntime> {
    lookup.default_config_path = resolve_default_config_path();
    resolve_provider_with_default(lookup).await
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

async fn resolve_provider_with_default(lookup: ProviderLookup<'_>) -> Result<ResolvedRuntime> {
    let user_catalog_path = lookup
        .default_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(|dir| dir.join("models.toml"));
    let project_catalog_path = lookup
        .project_root
        .map(|root| root.join(".ox").join("models.toml"));
    let catalog = ModelCatalog::load_from(
        user_catalog_path.as_deref(),
        project_catalog_path.as_deref(),
    )?;

    if let Some(source) = resolve_config_source(lookup.config_path, lookup.default_config_path) {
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
            return resolve_runtime_from_config(
                loaded,
                &path,
                lookup.model_arg,
                lookup.profile_arg,
                lookup.base_url,
                lookup.api_key,
                &catalog,
            );
        }
    }

    let model = lookup
        .model_arg
        .context("pass --model <id>, --config <path>, or configure ~/.config/ox/config.toml with default_model")?
        .to_owned();
    let catalog_entry = catalog.get(&model);

    Ok(ResolvedRuntime {
        provider: ProviderConfig {
            wire: ProviderWire::Google,
            base_url: lookup.base_url,
            api_key: lookup.api_key,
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
        model_display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
        max_output_tokens: catalog_entry.map(|entry| entry.max_output_tokens),
        context_window: catalog_entry.map(|entry| u64::from(entry.context_window)),
        reasoning_effort: None,
        hooks: Vec::new(),
        plugins: Vec::new(),
        theme: None,
        memory: MemoryConfig::default(),
        statusline: StatusLineConfig::default(),
        tui: TuiConfigPatch::default(),
    })
}

fn resolve_runtime_from_config(
    loaded: LoadedConfig,
    path: &Path,
    model_arg: Option<&str>,
    profile_arg: Option<&str>,
    base_url: Option<String>,
    api_key: Option<String>,
    catalog: &ModelCatalog,
) -> Result<ResolvedRuntime> {
    let resolved_theme = loaded.config.theme.as_deref().map(|theme| {
        loaded
            .resolve_theme(theme)
            .map_or_else(|| theme.to_owned(), |p| p.display().to_string())
    });
    let cfg = loaded.config;

    let model_key = match (model_arg, profile_arg) {
        (Some(name), _) => {
            if cfg.models.contains_key(name) {
                name
            } else {
                cfg.profiles.get(name).map_or(name, String::as_str)
            }
        }

        (None, Some(profile)) => cfg.resolve_profile(profile).with_context(|| {
            format!(
                "profile `{profile}` not found and no default_model set in {}",
                path.display()
            )
        })?,

        (None, None) => cfg.default_model.as_deref().with_context(|| {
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

    let catalog_entry = catalog.get(&model_cfg.model);
    let max_output_tokens = model_cfg
        .max_output_tokens
        .or_else(|| catalog_entry.map(|entry| entry.max_output_tokens));
    let context_window = catalog_entry.map(|entry| u64::from(entry.context_window));

    Ok(ResolvedRuntime {
        provider: provider_cfg,
        wire_model: model_cfg.model.clone(),
        model_display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
        max_output_tokens,
        context_window,
        reasoning_effort: model_cfg.reasoning_effort,
        hooks: cfg.hooks,
        plugins: cfg.plugins,
        theme: resolved_theme,
        memory: cfg.memory,
        statusline: cfg.statusline,
        tui: cfg.tui,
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
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
    use ox_core::memory::MemoryConfig;
    use ox_core::plugin::PluginConfig;
    use ox_core::session::SessionStore;
    use ox_core::skills::SkillRegistry;
    use ox_core::trust::{TrustDecision, TrustStore};
    use ox_tui::Theme;

    use super::{
        AgentRunParams, ChatArgs, Cli, Command, ProviderArgs, ProviderLookup, RunArgs,
        SessionsCommand, build_chat_agent_with_default_config, build_system_prompt,
        build_tools_and_plugins, build_wire, discover_skills, open_session_store,
        render_agent_stream, resolve_default_config_path_from, resolve_provider,
        resolve_provider_with_default, resolve_reasoning_effort_with_user_catalog,
        resolve_session_mode, resolve_theme, resolve_workdir, resolve_workspace_trust_in_store,
        run_agent_with_io, run_sessions_command,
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
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: Some("gemini-4-hydrogen".into()),
                    profile: None,
                    system: Some("be concise".into()),
                    base_url: None,
                    api_key: Some("test-key".into()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                trust: false,
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent should succeed");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(app.theme(), &Theme::default());
        assert!(app.context_window().is_some());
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
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    model: None,
                    profile: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                trust: false,
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with config should succeed");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(
            app.theme(),
            &Theme::by_name("catppuccin-mocha").expect("builtin theme")
        );
        assert!(plugins.is_empty());

        let err = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: None,
                    profile: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                trust: false,
            },
            None,
            false,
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
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: cfg.clone(),
                prompt: "hello".into(),
                store: Some(&store),
                session_mode: &SessionMode::New,
                hooks: Vec::new(),
                plugins: Vec::new(),
                skills: Arc::new(SkillRegistry::new()),
            },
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
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: cfg.clone(),
                prompt: "follow up".into(),
                store: Some(&store),
                session_mode: &SessionMode::Resume(session_id.clone()),
                hooks: Vec::new(),
                plugins: Vec::new(),
                skills: Arc::new(SkillRegistry::new()),
            },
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
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: cfg,
                prompt: "throwaway".into(),
                store: None,
                session_mode: &SessionMode::Ephemeral,
                hooks: Vec::new(),
                plugins: Vec::new(),
                skills: Arc::new(SkillRegistry::new()),
            },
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
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: AgentConfig::new("gemini-4-hydrogen"),
                prompt: "run plugin".into(),
                store: None,
                session_mode: &SessionMode::Ephemeral,
                hooks,
                plugins,
                skills: Arc::new(SkillRegistry::new()),
            },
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
            indoc! {"
                Working
                Done
            "}
        );
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            indoc! {"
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
        let runtime = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            base_url: Some("https://override.invalid".into()),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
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
        assert!(runtime.context_window.is_some());
        assert_eq!(runtime.reasoning_effort, None);
        assert_eq!(runtime.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(runtime.hooks.len(), 1);
        assert_eq!(runtime.plugins.len(), 1);

        // Explicit model with existing config credentials does not get overwritten by cli api_key
        let runtime = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            model_arg: Some("claude"),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve explicit model");
        assert_eq!(runtime.provider.wire, ProviderWire::Anthropic);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("from-config"));
        assert_eq!(runtime.wire_model, "claude-sonnet-5-5");
        assert!(runtime.max_output_tokens.is_some());
        assert!(runtime.context_window.is_some());
        assert_eq!(runtime.reasoning_effort, None);
    }

    #[tokio::test]
    async fn resolve_provider_reports_config_and_lookup_errors() {
        let file = NamedTempFile::new().expect("create temp config");
        let toml = indoc! {r#"
            [models.orphan]
            provider = "missing-provider"
            model = "x"
        "#};
        tokio::fs::write(file.path(), toml)
            .await
            .expect("write config");

        let err = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            model_arg: Some("unknown"),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("unknown model must fail");
        assert!(err.to_string().contains("model `unknown` not found"));

        let err = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            model_arg: Some("orphan"),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("unknown provider must fail");
        assert!(
            err.to_string()
                .contains("provider `missing-provider` not found")
        );

        let err = resolve_provider(ProviderLookup {
            config_path: Some(PathBuf::from("/nonexistent/ox-config.toml")),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("missing config file must fail");
        assert!(err.to_string().contains("failed to read config"));

        let no_default = NamedTempFile::new().expect("create temp config");
        tokio::fs::write(no_default.path(), "")
            .await
            .expect("write empty config");
        let err = resolve_provider(ProviderLookup {
            config_path: Some(no_default.path().to_path_buf()),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("missing default_model must fail");
        assert!(err.to_string().contains("no default_model set"));
    }

    #[tokio::test]
    async fn resolve_provider_without_config_uses_google_and_requires_model() {
        let runtime = resolve_provider_with_default(ProviderLookup {
            model_arg: Some("gemini-4-hydrogen"),
            base_url: Some("https://example.invalid".into()),
            api_key: Some("key".into()),
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve without config");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.provider.base_url.as_deref(),
            Some("https://example.invalid")
        );
        assert_eq!(runtime.provider.api_key.as_deref(), Some("key"));
        assert_eq!(runtime.wire_model, "gemini-4-hydrogen");
        assert!(runtime.max_output_tokens.is_some());
        assert!(runtime.context_window.is_some());
        assert_eq!(runtime.reasoning_effort, None);
        assert_eq!(runtime.hooks, []);
        assert_eq!(runtime.plugins, []);
        assert_eq!(runtime.theme, None);

        let err = resolve_provider_with_default(ProviderLookup::default())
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
        let runtime = resolve_provider_with_default(ProviderLookup {
            default_config_path: Some(default_file.path().to_path_buf()),
            ..ProviderLookup::default()
        })
        .await
        .expect("auto-discover default config");
        assert_eq!(runtime.provider.wire, ProviderWire::Google);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("default-key"));
        assert_eq!(runtime.wire_model, "gemini-4-hydrogen");

        // Explicit config takes precedence over default config
        let runtime = resolve_provider_with_default(ProviderLookup {
            config_path: Some(explicit_file.path().to_path_buf()),
            default_config_path: Some(default_file.path().to_path_buf()),
            ..ProviderLookup::default()
        })
        .await
        .expect("explicit config overrides default");
        assert_eq!(runtime.provider.wire, ProviderWire::Anthropic);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("explicit-key"));
        assert_eq!(runtime.wire_model, "claude-sonnet-5-5");

        // Missing explicit config returns an error even when default config exists
        let err = resolve_provider_with_default(ProviderLookup {
            config_path: Some(PathBuf::from("/nonexistent/explicit-ox.toml")),
            default_config_path: Some(default_file.path().to_path_buf()),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("missing explicit config must fail");
        assert!(err.to_string().contains("failed to read config"));

        // Missing default config falls back to built-in defaults
        let runtime = resolve_provider_with_default(ProviderLookup {
            default_config_path: Some(PathBuf::from("/nonexistent/default-ox.toml")),
            model_arg: Some("gpt-6.2"),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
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

        let runtime = resolve_provider_with_default(ProviderLookup {
            default_config_path: Some(root.join("config.toml")),
            ..ProviderLookup::default()
        })
        .await
        .expect("load directory-only default config root");
        assert_eq!(runtime.provider.wire, ProviderWire::OpenAi);
        assert_eq!(runtime.provider.api_key.as_deref(), Some("dir-key"));
        assert_eq!(runtime.wire_model, "gpt-dir");
    }

    #[tokio::test]
    async fn resolve_provider_supports_profiles_catalog_and_statusline() {
        let file = NamedTempFile::new().expect("create temp config");
        let toml = indoc! {r#"
            default_model = "fast"

            [profiles]
            flagship = "smart"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "test-key"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"

            [models.smart]
            provider = "anthropic"
            model = "claude-sonnet-5-5"

            [statusline]
            command = ["echo", "custom-status"]
        "#};
        tokio::fs::write(file.path(), toml)
            .await
            .expect("write config");

        let by_profile = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            profile_arg: Some("flagship"),
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve via --profile");
        assert_eq!(by_profile.wire_model, "claude-sonnet-5-5");
        assert!(by_profile.context_window.is_some());
        assert!(by_profile.max_output_tokens.is_some());
        assert_eq!(
            by_profile.statusline.command,
            Some(vec!["echo".into(), "custom-status".into()])
        );

        let by_model_alias = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            model_arg: Some("flagship"),
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve profile name via --model");
        assert_eq!(by_model_alias.wire_model, "claude-sonnet-5-5");

        let fallback_profile = resolve_provider(ProviderLookup {
            config_path: Some(file.path().to_path_buf()),
            profile_arg: Some("unknown-profile"),
            ..ProviderLookup::default()
        })
        .await
        .expect("unknown profile falls back to default_model");
        assert_eq!(fallback_profile.wire_model, "gemini-4-hydrogen");

        let no_default = NamedTempFile::new().expect("create temp config without default_model");
        let toml_no_default = indoc! {r#"
            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
        "#};
        tokio::fs::write(no_default.path(), toml_no_default)
            .await
            .expect("write config without default_model");

        let err = resolve_provider(ProviderLookup {
            config_path: Some(no_default.path().to_path_buf()),
            profile_arg: Some("missing-profile"),
            ..ProviderLookup::default()
        })
        .await
        .expect_err("unknown profile without default_model should error");
        assert!(
            err.to_string()
                .contains("profile `missing-profile` not found"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn build_system_prompt_assembles_instructions_memory_skills_and_trust_gated_overrides() {
        let dir = TempDir::new().expect("create temp workspace");
        let memory_dir = dir.path().join(".ox").join("memory");
        std::fs::create_dir_all(&memory_dir).expect("create memory dir");
        std::fs::write(memory_dir.join("MEMORY.md"), "- Remember clippy rules\n")
            .expect("write MEMORY.md");

        let skill_dir = dir.path().join(".ox").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: demo
                description: Demo skill
                ---
                Use demo instructions.
            "},
        )
        .expect("write SKILL.md");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("instructions.md"), "Overridden base")
            .expect("write prompt override");

        let memory_cfg = MemoryConfig {
            mode: ox_core::memory::MemoryMode::Local,
            dir: None,
        };

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &trusted_skills,
            TrustDecision::Allowed,
        )
        .expect("build trusted system prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains("Overridden base"));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("Remember clippy rules"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &untrusted_skills,
            TrustDecision::Untrusted,
        )
        .expect("build untrusted system prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Base instructions"));
        assert!(!untrusted_prompt.contains("Overridden base"));
        assert!(!untrusted_prompt.contains("Remember clippy rules"));
    }

    #[test]
    fn resolve_workspace_trust_in_store_prompts_and_persists_approval() {
        let dir = TempDir::new().expect("create temp workspace");
        let trust_file = dir.path().join("trusted.toml");
        let mut store = TrustStore::load(&trust_file).expect("load empty trust store");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                false,
                std::io::Cursor::new(b""),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert_eq!(out, b"");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"n\n"),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert!(
            String::from_utf8(out)
                .expect("utf8")
                .contains("Trust workspace")
        );

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"y\n"),
                &mut out,
            ),
            TrustDecision::Allowed
        );
        assert!(store.is_trusted(dir.path()).expect("check trust"));

        let reloaded = TrustStore::load(&trust_file).expect("reload trust store");
        assert!(reloaded.is_trusted(dir.path()).expect("persisted trust"));
    }

    #[tokio::test]
    async fn build_tools_and_plugins_registers_subagent_and_load_skill_tools() {
        let dir = TempDir::new().expect("create temp dir");
        let skill_dir = dir.path().join(".ox").join("skills").join("helper");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: helper
                description: Helper skill
                ---
                Help body.
            "},
        )
        .expect("write SKILL.md");

        let skills = discover_skills(dir.path(), TrustDecision::Allowed);
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(Vec::new()));
        let hooks = HookRunner::new(Vec::new());
        let (tools, plugins) = build_tools_and_plugins(
            &[],
            &skills,
            &wire,
            "gemini-4-hydrogen",
            DEFAULT_MAX_TURNS,
            &hooks,
        )
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_some());
    }
}
