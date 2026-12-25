//! `ox daemon`, `ox attach`, `ox run --daemon`, and `ox acp --daemon` CLI handlers and runtime
//! wiring.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use clap::{Args, Subcommand};
use ox_acp::{
    AcpConfig, AcpSession, AcpSessionRequest, CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL,
    SessionFactory, SessionHost, SessionHostConfig, encode_user_attachment_content,
};
use ox_core::agent::CancellationToken;
use ox_core::attachments::load_attachment_from_path;
use ox_core::hooks::HookRunner;
use ox_core::plugin::{PluginClient, PluginConfig, PluginLifecycleEvent};
use ox_core::session::SessionStore;
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonConfig, DaemonFrame, DaemonServer, DaemonServerConfig,
    WorkspacePool, WorkspacePoolKey, resolve_socket_path, spawn_detached_daemon,
    wait_for_daemon_connect,
};
use ox_jsonrpc::LineReader;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::interactive::acp::AcpSessionFactory;
use crate::runtime::{
    resolve_config_source, resolve_default_config_path, resolve_workdir, wait_for_shutdown_signal,
};
use crate::sessions::{SessionMode, open_shared_session_store};
use crate::workspace::{
    PluginSpawnInputs, ResolveWorkspaceOptions, SessionCallbackSet, WorkspaceHostCallback,
    WorkspacePlugins, WorkspaceRuntime, is_daemon_global_plugin, shutdown_plugins,
    spawn_plugins_and_hooks, start_peer_session_handle,
};
use crate::{ProviderArgs, RunArgs, SessionStorageArgs, WorkspaceArgs};

const DAEMON_START_WAIT: Duration = Duration::from_secs(10);
const DAEMON_STOP_WAIT: Duration = Duration::from_secs(5);
const WORKSPACE_POOL_DRAIN_INTERVAL: Duration = Duration::from_secs(60);
const WORKSPACE_POOL_IDLE_TTL: Duration = Duration::from_secs(300);

pub(crate) fn load_daemon_config(explicit_config: Option<&Path>) -> Result<DaemonConfig> {
    Ok(load_daemon_and_attachment_config(explicit_config)?.0)
}

pub(crate) fn load_daemon_and_attachment_config(
    explicit_config: Option<&Path>,
) -> Result<(DaemonConfig, usize)> {
    load_daemon_and_attachment_config_from(explicit_config, resolve_default_config_path())
}

fn load_daemon_and_attachment_config_from(
    explicit_config: Option<&Path>,
    default_config_path: Option<PathBuf>,
) -> Result<(DaemonConfig, usize)> {
    let Some(source) =
        resolve_config_source(explicit_config.map(Path::to_path_buf), default_config_path)
    else {
        return Ok((
            DaemonConfig::default(),
            ox_core::config::DEFAULT_MAX_ATTACHMENT_BYTES,
        ));
    };
    let loaded = source.load()?;
    let daemon = DaemonConfig::from_table(&loaded.config.daemon)?;
    Ok((daemon, loaded.config.attachments.max_bytes))
}

/// Shared runtime flags for starting or restarting `ox daemon`.
#[derive(Debug, Default, Args)]
pub(crate) struct DaemonRuntimeArgs {
    /// Override the SQLite session database path.
    #[arg(long)]
    pub(crate) session_db: Option<PathBuf>,
    /// Run without persisting sessions to SQLite.
    #[arg(long)]
    pub(crate) no_session: bool,
    /// Trust working directories when creating sessions.
    #[arg(long)]
    pub(crate) trust: bool,
}

/// Subcommands for `ox daemon`.
#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the local session host daemon.
    Start {
        /// Run in the foreground instead of detaching (for systemd / launchd / debugging).
        #[arg(long)]
        foreground: bool,
        /// Internal flag set when transparently auto-started by a client to enable idle shutdown.
        #[arg(long, hide = true)]
        auto_started: bool,
        /// Shared daemon runtime flags.
        #[command(flatten)]
        runtime: DaemonRuntimeArgs,
    },
    /// Stop a running local daemon.
    Stop {
        /// Force immediate shutdown without waiting for active turns.
        #[arg(long)]
        force: bool,
    },
    /// Show daemon status and live hosted sessions.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop any running daemon and start a fresh background instance.
    Restart {
        /// Shared daemon runtime flags.
        #[command(flatten)]
        runtime: DaemonRuntimeArgs,
    },
}

/// Flags for `ox attach <session-id>`.
#[derive(Debug, Args)]
pub(crate) struct AttachArgs {
    /// Identifier of a live daemon session to attach to.
    pub(crate) session_id: String,
    /// Attach as a read-only observer (do not receive permission or elicitation prompts).
    #[arg(long)]
    pub(crate) observer: bool,
    /// Path to the daemon Unix domain socket.
    #[arg(long, env = "OX_DAEMON_SOCKET", value_name = "PATH")]
    pub(crate) socket: Option<PathBuf>,
    /// Path to an `ox` TOML configuration file.
    #[arg(long, env = "OX_CONFIG")]
    pub(crate) config: Option<PathBuf>,
}

/// Dispatches `ox daemon <action>`.
pub(crate) async fn run_daemon_command(
    action: DaemonCommand,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    mut stdout: impl Write,
) -> Result<()> {
    let daemon_cfg = load_daemon_config(config.as_deref())?;
    let socket_path = resolve_socket_path(socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
    match action {
        DaemonCommand::Start {
            foreground,
            auto_started,
            runtime,
        } => {
            if foreground {
                run_daemon_foreground(
                    socket_path,
                    auto_started,
                    daemon_cfg,
                    config,
                    runtime.session_db,
                    runtime.no_session,
                    runtime.trust,
                )
                .await
            } else {
                start_daemon_background(
                    &socket_path,
                    config.as_deref(),
                    runtime.session_db.as_deref(),
                    runtime.no_session,
                    runtime.trust,
                    &mut stdout,
                )
                .await
            }
        }

        DaemonCommand::Stop { force } => stop_daemon(&socket_path, force, &mut stdout).await,

        DaemonCommand::Status { json } => {
            print_daemon_status(&socket_path, json, &mut stdout).await
        }

        DaemonCommand::Restart { runtime } => {
            let mut sink = std::io::sink();
            stop_daemon(&socket_path, false, &mut sink).await?;
            start_daemon_background(
                &socket_path,
                config.as_deref(),
                runtime.session_db.as_deref(),
                runtime.no_session,
                runtime.trust,
                &mut stdout,
            )
            .await
        }
    }
}

/// Attaches to an existing live daemon session and streams updates until Ctrl-C or session close.
pub(crate) async fn run_attach(
    args: AttachArgs,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
    let daemon_cfg = load_daemon_config(args.config.as_deref())?;
    let socket_path =
        resolve_socket_path(args.socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
    let mut client = DaemonClient::connect(&socket_path).await.with_context(|| {
        format!(
            "ox daemon is not running at {} (start it with `ox daemon start`)",
            socket_path.display()
        )
    })?;
    _ = client.initialize(None).await?;

    let mode = if args.observer {
        DaemonAttachMode::Observer
    } else {
        DaemonAttachMode::Interactive
    };
    let attached = client.attach(&args.session_id, mode, None).await?;
    writeln!(
        stderr,
        "[daemon] attached to {} (mode={}, state={}, seq={}, replay={})",
        attached.session_id,
        if args.observer {
            "observer"
        } else {
            "interactive"
        },
        attached.state,
        attached.latest_seq,
        attached.replayed_from
    )?;

    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    let mut wrote_text = false;
    let mut ends_with_newline = false;

    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                _ = client.detach(&args.session_id).await;
                _ = client.close_connection().await;
                writeln!(stderr, "[daemon] detached from {}", args.session_id)?;
                break;
            }
            frame = client.next_frame() => {
                let Some(frame) = frame? else {
                    if wrote_text && !ends_with_newline {
                        writeln!(stdout)?;
                    }
                    break;
                };
                handle_daemon_stream_frame(
                    &mut client,
                    frame,
                    &mut stdout,
                    &mut stderr,
                    &mut wrote_text,
                    &mut ends_with_newline,
                    args.observer,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// Runs `ox run` through the local session host daemon (supporting `--detach`).
pub(crate) async fn run_headless_via_daemon(
    args: RunArgs,
    socket_path: &Path,
    attachment_max_bytes: usize,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
    validate_daemon_client_overrides(
        &args.workspace,
        &args.session.storage,
        DaemonOverrideMode::Run,
    )?;
    let workdir = resolve_workdir(args.workspace.cwd.clone())?;
    let prompt_blocks =
        build_daemon_prompt_blocks(&args.prompt, &args.attach, attachment_max_bytes)?;
    let mut client = DaemonClient::connect_or_autostart(socket_path, None, &[]).await?;
    _ = client.initialize(None).await?;

    let (session_id, created_new) =
        open_or_create_daemon_session(&mut client, args.session.to_mode(), &workdir, &mut stderr)
            .await?;
    if let Err(err) = apply_daemon_run_config_options(&mut client, &session_id, &args).await {
        if created_new {
            _ = client
                .call("session/close", json!({ "sessionId": session_id }))
                .await;
        }
        _ = client.close_connection().await;
        return Err(err);
    }

    let prompt_req_id = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }),
        )
        .await?;

    if args.detach {
        writeln!(stdout, "{session_id}")?;
        stdout.flush()?;
        writeln!(stderr, "[session] {session_id} (detached)")?;
        _ = client.detach(&session_id).await;
        _ = client.close_connection().await;
        return Ok(());
    }

    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    let mut wrote_text = false;
    let mut ends_with_newline = false;

    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                _ = client.detach(&session_id).await;
                _ = client.close_connection().await;
                bail!("interrupted");
            }
            frame = client.next_frame() => {
                let Some(frame) = frame? else {
                    if wrote_text && !ends_with_newline {
                        writeln!(stdout)?;
                    }
                    bail!("daemon closed connection before prompt completed");
                };
                if let DaemonFrame::Response(resp) = &frame
                    && resp.id == prompt_req_id
                {
                    if wrote_text && !ends_with_newline {
                        writeln!(stdout)?;
                    }
                    if let Some(err) = &resp.error {
                        _ = client.detach(&session_id).await;
                        _ = client.close_connection().await;
                        bail!("{}", err.message);
                    }
                    writeln!(stderr, "[session] {session_id}")?;
                    _ = client.detach(&session_id).await;
                    _ = client.close_connection().await;
                    return Ok(());
                }
                handle_daemon_stream_frame(
                    &mut client,
                    frame,
                    &mut stdout,
                    &mut stderr,
                    &mut wrote_text,
                    &mut ends_with_newline,
                    false,
                )
                .await?;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonOverrideMode {
    Run,
    AcpBridge,
}

pub(crate) fn validate_daemon_client_overrides(
    workspace: &WorkspaceArgs,
    storage: &SessionStorageArgs,
    mode: DaemonOverrideMode,
) -> Result<()> {
    let context = match mode {
        DaemonOverrideMode::Run => "per run in daemon mode",
        DaemonOverrideMode::AcpBridge => "in ACP daemon bridge mode",
    };

    if workspace.trust {
        bail!(
            "--trust cannot be passed {context} because it would widen trust across the shared daemon \
             (add the directory to $XDG_STATE_HOME/ox/trusted.toml, start the daemon explicitly with \
             `ox daemon start --trust`, or pass --no-daemon to run standalone)"
        );
    }

    let mut daemon_startup_only = Vec::new();
    if workspace.provider.config.is_some() {
        daemon_startup_only.push("--config");
    }
    if storage.session_db.is_some() {
        daemon_startup_only.push("--session-db");
    }
    if storage.no_session {
        daemon_startup_only.push("--no-session");
    }
    if !daemon_startup_only.is_empty() {
        bail!(
            "{} cannot be overridden {context} \
             (configure them on `ox daemon start` / `ox daemon restart`, or pass --no-daemon to run standalone)",
            daemon_startup_only.join(", ")
        );
    }

    let mut unsupported = Vec::new();
    if mode == DaemonOverrideMode::AcpBridge {
        if workspace.cwd.is_some() {
            unsupported.push("--cwd");
        }
        if workspace.provider.model.is_some() {
            unsupported.push("--model");
        }
        if workspace.provider.reasoning_effort.is_some() {
            unsupported.push("--reasoning-effort");
        }
        if workspace.mode.is_some() {
            unsupported.push("--mode");
        }
    }
    if workspace.provider.profile.is_some() {
        unsupported.push("--profile");
    }
    if workspace.provider.base_url.is_some() {
        unsupported.push("--base-url");
    }
    if workspace.provider.api_key.is_some() {
        unsupported.push("--api-key");
    }
    if workspace.provider.system.is_some() {
        unsupported.push("--system");
    }
    if workspace.max_turns.is_some() {
        unsupported.push("--max-turns");
    }
    if !unsupported.is_empty() {
        bail!(
            "{} cannot be overridden {context} (pass --no-daemon to run standalone)",
            unsupported.join(", ")
        );
    }
    Ok(())
}

async fn open_or_create_daemon_session(
    client: &mut DaemonClient,
    session_mode: Option<SessionMode>,
    workdir: &Path,
    stderr: &mut impl Write,
) -> Result<(String, bool)> {
    let cwd = workdir.display().to_string();
    match session_mode {
        Some(SessionMode::Resume(id)) => {
            _ = client
                .call("session/resume", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            writeln!(stderr, "[session] resumed {id}")?;
            Ok((id, false))
        }
        Some(SessionMode::Continue) => {
            if let Some(latest_id) = latest_session_id_for_cwd(client, &cwd).await? {
                _ = client
                    .call(
                        "session/resume",
                        json!({ "sessionId": latest_id, "cwd": cwd }),
                    )
                    .await?;
                writeln!(stderr, "[session] resumed {latest_id}")?;
                Ok((latest_id, false))
            } else {
                let res = client.call("session/new", json!({ "cwd": cwd })).await?;
                let id = res["sessionId"]
                    .as_str()
                    .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
                    .to_owned();
                Ok((id, true))
            }
        }
        Some(SessionMode::Fork(id)) => {
            let res = client
                .call("session/fork", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            let new_id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/fork response missing sessionId"))?
                .to_owned();
            writeln!(stderr, "[session] forked {new_id}")?;
            Ok((new_id, true))
        }
        Some(SessionMode::ForkLatest) => {
            let latest_id = latest_session_id_for_cwd(client, &cwd)
                .await?
                .ok_or_else(|| anyhow!("no prior session found for {cwd} to fork"))?;
            let res = client
                .call(
                    "session/fork",
                    json!({ "sessionId": latest_id, "cwd": cwd }),
                )
                .await?;
            let new_id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/fork response missing sessionId"))?
                .to_owned();
            writeln!(stderr, "[session] forked {new_id}")?;
            Ok((new_id, true))
        }
        _ => {
            let res = client.call("session/new", json!({ "cwd": cwd })).await?;
            let id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
                .to_owned();
            Ok((id, true))
        }
    }
}

async fn apply_daemon_run_config_options(
    client: &mut DaemonClient,
    session_id: &str,
    args: &RunArgs,
) -> Result<()> {
    if let Some(model) = &args.workspace.provider.model {
        _ = client
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": CONFIG_ID_MODEL,
                    "value": model,
                }),
            )
            .await?;
    }
    if let Some(effort) = args.workspace.provider.reasoning_effort {
        _ = client
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": CONFIG_ID_THOUGHT_LEVEL,
                    "value": serde_json::to_value(effort)?,
                }),
            )
            .await?;
    }
    if let Some(mode) = args.workspace.mode {
        _ = client
            .call(
                "session/set_mode",
                json!({
                    "sessionId": session_id,
                    "modeId": mode.as_str(),
                }),
            )
            .await?;
    }
    Ok(())
}

async fn latest_session_id_for_cwd(client: &mut DaemonClient, cwd: &str) -> Result<Option<String>> {
    let res = client.call("session/list", json!({ "cwd": cwd })).await?;
    Ok(res
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn build_daemon_prompt_blocks(
    prompt: &str,
    attach: &[PathBuf],
    attachment_max_bytes: usize,
) -> Result<Vec<Value>> {
    let mut blocks = vec![json!({ "type": "text", "text": prompt })];
    for attach_path in attach {
        let block = load_attachment_from_path(attach_path, attachment_max_bytes)?;
        if let ox_core::message::ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } = block
            && let Some(encoded) =
                encode_user_attachment_content(&media_type, filename.as_deref(), &source)
        {
            blocks.push(encoded);
        }
    }
    Ok(blocks)
}

/// Runs `ox acp --daemon`: a thin stdio to Unix-socket NDJSON-RPC 2.0 bridge.
///
/// Client EOF or `shutdown` closes only this client connection on the daemon without killing live
/// hosted sessions.
pub(crate) async fn run_acp_daemon_bridge(socket_path: &Path) -> Result<()> {
    let stream = DaemonClient::connect_or_autostart_stream(socket_path, None, &[]).await?;
    bridge_stdio_to_unix(tokio::io::stdin(), tokio::io::stdout(), stream).await
}

/// Bridges NDJSON-RPC lines bidirectionally between `(stdin, stdout)` and a daemon `UnixStream`.
pub(crate) async fn bridge_stdio_to_unix<R, W>(
    stdin: R,
    mut stdout: W,
    stream: UnixStream,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let (sock_read, mut sock_write) = stream.into_split();
    let mut stdin_reader = LineReader::new(stdin);
    let mut sock_reader = LineReader::new(sock_read);

    let to_daemon = async {
        while let Some(mut line) = stdin_reader.read_line().await? {
            line.push('\n');
            sock_write.write_all(line.as_bytes()).await?;
            sock_write.flush().await?;
        }
        _ = sock_write.shutdown().await;
        Ok::<(), anyhow::Error>(())
    };

    let from_daemon = async {
        while let Some(mut line) = sock_reader.read_line().await? {
            line.push('\n');
            stdout.write_all(line.as_bytes()).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    };

    let (res_in, res_out) = tokio::join!(to_daemon, from_daemon);
    res_in?;
    res_out
}

async fn run_daemon_foreground(
    socket_path: PathBuf,
    auto_started: bool,
    daemon_cfg: DaemonConfig,
    config_path: Option<PathBuf>,
    session_db: Option<PathBuf>,
    no_session: bool,
    trust_flag: bool,
) -> Result<()> {
    let base_workspace_args = WorkspaceArgs {
        provider: ProviderArgs {
            config: config_path.clone(),
            ..ProviderArgs::default()
        },
        cwd: None,
        max_turns: None,
        trust: trust_flag,
        mode: None,
    };
    let base_ws = WorkspaceRuntime::resolve(
        &base_workspace_args,
        resolve_default_config_path(),
        ResolveWorkspaceOptions {
            interactive: false,
            clear_reasoning_effort: true,
            bundled_package_dirs: None,
        },
    )
    .await?;

    let acp_cfg = AcpConfig::from_table(&base_ws.runtime.acp)?;
    let session_store = open_shared_session_store(!no_session, session_db.clone())?;

    let (plugin_lifecycle_tx, plugin_lifecycle_rx) = mpsc::unbounded_channel();

    // Start daemon-global plugins once for the lifetime of the daemon, paired with their
    // effective startup config so workspaces that disable or override them are isolated.
    let global_plugin_configs: Vec<_> = base_ws
        .runtime
        .extensions
        .plugins
        .iter()
        .filter(|p| is_daemon_global_plugin(&p.name) && p.is_enabled())
        .cloned()
        .collect();
    let (global_cb, _global_hooks, global_plugins) = spawn_plugins_and_hooks(PluginSpawnInputs {
        workdir: &base_ws.workdir,
        plugins: &global_plugin_configs,
        hooks: Vec::new(),
        wire: &base_ws.wire,
        wire_model: &base_ws.runtime.model.wire_model,
        model_resolver: None,
        hint_tx: None,
        lifecycle_tx: Some(plugin_lifecycle_tx.clone()),
        task_event_tx: None,
    })
    .await?;
    let base_global_plugins: Vec<(PluginConfig, Arc<PluginClient>)> = global_plugin_configs
        .into_iter()
        .zip(global_plugins.iter().cloned())
        .collect();

    let workspace_pool = Arc::new(WorkspacePool::<PooledWorkspace>::new());
    let factory = Arc::new(DaemonSessionFactory {
        base_config_path: config_path,
        session_store: session_store.clone(),
        session_db,
        trust_flag,
        global_cb,
        base_global_plugins,
        workspace_pool: Arc::clone(&workspace_pool),
        plugin_lifecycle_tx,
    });

    let mut host_config =
        SessionHostConfig::daemon(base_ws.runtime.extensions.attachments.max_bytes);
    host_config.proxy_client_capabilities = acp_cfg.proxy_client_capabilities;
    host_config.session_store = session_store;
    host_config.detached_permission_policy = daemon_cfg.to_acp_detached_policy();
    host_config.plugin_lifecycle_rx = Some(plugin_lifecycle_rx);

    let host = SessionHost::new(host_config, factory);
    let shutdown = CancellationToken::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_shutdown.cancel();
    });

    let drain_task = spawn_workspace_pool_drain_task(Arc::clone(&workspace_pool), shutdown.clone());

    let idle_timeout = auto_started
        .then(|| daemon_cfg.idle_timeout())
        .filter(|d| !d.is_zero());
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path,
            auto_started,
            idle_timeout,
            shutdown: shutdown.clone(),
        },
        host,
    );

    let run_res = server.run().await;
    shutdown.cancel();
    _ = drain_task.await;

    for pooled in workspace_pool.drain_all() {
        shutdown_plugins(&pooled.workspace_clients).await;
    }
    shutdown_plugins(&global_plugins).await;
    run_res
}

fn spawn_workspace_pool_drain_task(
    pool: Arc<WorkspacePool<PooledWorkspace>>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(WORKSPACE_POOL_DRAIN_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    for pooled in pool.drain_idle(WORKSPACE_POOL_IDLE_TTL) {
                        shutdown_plugins(&pooled.workspace_clients).await;
                    }
                }
            }
        }
    })
}

struct PooledWorkspace {
    workspace_clients: Vec<Arc<PluginClient>>,
    host_callback: Arc<WorkspaceHostCallback>,
}

struct DaemonSessionFactory {
    base_config_path: Option<PathBuf>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    trust_flag: bool,
    global_cb: Arc<WorkspaceHostCallback>,
    base_global_plugins: Vec<(PluginConfig, Arc<PluginClient>)>,
    workspace_pool: Arc<WorkspacePool<PooledWorkspace>>,
    plugin_lifecycle_tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
}

#[async_trait]
impl SessionFactory for DaemonSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let ws_args = WorkspaceArgs {
            provider: ProviderArgs {
                config: self.base_config_path.clone(),
                ..ProviderArgs::default()
            },
            cwd: req.cwd.clone(),
            max_turns: None,
            trust: self.trust_flag,
            mode: None,
        };
        let ws = WorkspaceRuntime::resolve(
            &ws_args,
            resolve_default_config_path(),
            ResolveWorkspaceOptions {
                interactive: false,
                clear_reasoning_effort: true,
                bundled_package_dirs: None,
            },
        )
        .await?;
        let canonical_workdir =
            std::fs::canonicalize(&ws.workdir).unwrap_or_else(|_| ws.workdir.clone());

        let (shared_globals, pooled_plugin_configs) = partition_daemon_session_plugins(
            &ws.runtime.extensions.plugins,
            &self.base_global_plugins,
        );
        let lease = self
            .acquire_workspace_lease(&ws, &canonical_workdir, pooled_plugin_configs)
            .await?;

        let mut combined_clients =
            Vec::with_capacity(shared_globals.len() + lease.get().workspace_clients.len());
        combined_clients.extend(shared_globals.iter().cloned());
        combined_clients.extend(lease.get().workspace_clients.iter().cloned());
        let combined_hook_runner = HookRunner::new(ws.runtime.extensions.hooks.clone())
            .with_plugins(combined_clients.clone());
        let host_callbacks = if shared_globals.is_empty() {
            SessionCallbackSet::single(Arc::clone(&lease.get().host_callback))
        } else {
            SessionCallbackSet::from_callbacks([
                Arc::clone(&lease.get().host_callback),
                Arc::clone(&self.global_cb),
            ])
        };
        let acp_factory = AcpSessionFactory {
            ws,
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&lease.get().host_callback),
                hook_runner: combined_hook_runner,
                clients: combined_clients,
            },
            session_store: self.session_store.clone(),
            session_db: self.session_db.clone(),
            explicit_config: self.base_config_path.clone(),
            explicit_system: None,
            cli_reasoning_effort: None,
            cli_mode: None,
            max_turns: None,
            trust_flag: self.trust_flag,
        };

        let peer_session_id = req.session_id.clone();
        let mut session = acp_factory
            .create_session_with_callbacks(req, host_callbacks)
            .await?;
        session = attach_peer_registry_handle(session, peer_session_id, canonical_workdir);
        Ok(session.with_on_shutdown(move || async move {
            drop(lease);
        }))
    }
}

/// Splits a workspace's effective plugins into (unchanged daemon-global singletons, workspace-pooled
/// plugin configs). Disabled global plugins are omitted completely, and global plugins whose
/// effective config differs from daemon startup are pooled per workspace config hash.
fn partition_daemon_session_plugins<C: Clone>(
    effective_plugins: &[PluginConfig],
    base_globals: &[(PluginConfig, C)],
) -> (Vec<C>, Vec<PluginConfig>) {
    let mut shared_globals = Vec::new();
    let mut pooled_configs = Vec::new();

    for cfg in effective_plugins {
        if !cfg.is_enabled() {
            continue;
        }
        if is_daemon_global_plugin(&cfg.name)
            && let Some((_, client)) = base_globals.iter().find(|(base_cfg, _)| base_cfg == cfg)
        {
            shared_globals.push(client.clone());
            continue;
        }
        pooled_configs.push(cfg.clone());
    }

    (shared_globals, pooled_configs)
}

impl DaemonSessionFactory {
    async fn acquire_workspace_lease(
        &self,
        ws: &WorkspaceRuntime,
        canonical_workdir: &Path,
        pooled_plugin_configs: Vec<PluginConfig>,
    ) -> Result<ox_daemon::WorkspaceLease<PooledWorkspace>> {
        let sandbox_spec = ws.runtime.extensions.sandbox.resolve(canonical_workdir);
        let pool_key = WorkspacePoolKey::new(
            canonical_workdir.to_path_buf(),
            ws.trust,
            &sandbox_spec,
            &pooled_plugin_configs,
            &ws.runtime.extensions.hooks,
        )?;

        let model_resolver = ws.runtime.build_model_resolver(Arc::clone(&ws.wire), None);
        let hooks = ws.runtime.extensions.hooks.clone();
        let wire_for_pool = Arc::clone(&ws.wire);
        let wire_model_for_pool = ws.runtime.model.wire_model.clone();
        let workdir_for_pool = canonical_workdir.to_path_buf();
        let lifecycle_tx = self.plugin_lifecycle_tx.clone();

        self.workspace_pool
            .acquire(pool_key, move || async move {
                let (host_callback, _hook_runner, workspace_clients) =
                    spawn_plugins_and_hooks(PluginSpawnInputs {
                        workdir: &workdir_for_pool,
                        plugins: &pooled_plugin_configs,
                        hooks,
                        wire: &wire_for_pool,
                        wire_model: &wire_model_for_pool,
                        model_resolver: Some(model_resolver),
                        hint_tx: None,
                        lifecycle_tx: Some(lifecycle_tx),
                        task_event_tx: None,
                    })
                    .await?;
                Ok(PooledWorkspace {
                    workspace_clients,
                    host_callback,
                })
            })
            .await
    }
}

fn attach_peer_registry_handle(
    mut session: AcpSession,
    peer_session_id: String,
    canonical_workdir: PathBuf,
) -> AcpSession {
    let Some(peer_mailbox) = session.team().map(|team| Arc::clone(team.mailbox())) else {
        return session;
    };
    if let Some(peer_handle) =
        start_peer_session_handle(peer_mailbox, peer_session_id, canonical_workdir, None)
    {
        session = session.with_on_shutdown(move || async move {
            peer_handle.shutdown().await;
        });
    }
    session
}

async fn start_daemon_background(
    socket_path: &Path,
    config_path: Option<&Path>,
    session_db: Option<&Path>,
    no_session: bool,
    trust: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    if let Ok(mut client) = DaemonClient::connect(socket_path).await
        && let Ok(status) = client.status().await
    {
        writeln!(
            stdout,
            "ox daemon is already running (pid {}, socket {})",
            status.pid, status.socket_path
        )?;
        return Ok(());
    }

    let extra_args = build_daemon_start_args(config_path, session_db, no_session, trust);
    spawn_detached_daemon(socket_path, None, false, &extra_args)?;
    let mut client = wait_for_daemon_connect(socket_path, DAEMON_START_WAIT).await?;
    let status = client.status().await?;
    writeln!(
        stdout,
        "ox daemon started (pid {}, socket {})",
        status.pid, status.socket_path
    )?;
    Ok(())
}

async fn stop_daemon(socket_path: &Path, force: bool, stdout: &mut impl Write) -> Result<()> {
    stop_daemon_with_timeout(socket_path, force, DAEMON_STOP_WAIT, stdout).await
}

async fn stop_daemon_with_timeout(
    socket_path: &Path,
    force: bool,
    timeout: Duration,
    stdout: &mut impl Write,
) -> Result<()> {
    let mut client = match DaemonClient::connect(socket_path).await {
        Ok(client) => client,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            writeln!(
                stdout,
                "ox daemon is not running ({})",
                socket_path.display()
            )?;
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to connect to ox daemon at {}",
                    socket_path.display()
                )
            });
        }
    };

    client.shutdown(force).await?;
    drop(client);

    let deadline = tokio::time::Instant::now() + timeout;
    let mut stopped = false;
    while tokio::time::Instant::now() < deadline {
        if DaemonClient::connect(socket_path).await.is_err() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    if !stopped {
        bail!(
            "timed out waiting for ox daemon at {} to stop (retry with --force)",
            socket_path.display()
        );
    }

    writeln!(stdout, "ox daemon stopped ({})", socket_path.display())?;
    Ok(())
}

async fn print_daemon_status(
    socket_path: &Path,
    as_json: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    let mut client = match DaemonClient::connect(socket_path).await {
        Ok(client) => client,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            if as_json {
                writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "running": false,
                        "socketPath": socket_path.display().to_string(),
                    }))?
                )?;
            } else {
                writeln!(
                    stdout,
                    "ox daemon: stopped (socket: {})",
                    socket_path.display()
                )?;
            }
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to connect to ox daemon at {}",
                    socket_path.display()
                )
            });
        }
    };

    let status = client.status().await?;
    let sessions = client.list_sessions(None).await?;
    _ = client.close_connection().await;

    if as_json {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": true,
                "status": status,
                "sessions": sessions.sessions,
            }))?
        )?;
        return Ok(());
    }

    writeln!(stdout, "ox daemon: running (pid {})", status.pid)?;
    writeln!(stdout, "  socket:    {}", status.socket_path)?;
    writeln!(stdout, "  version:   {}", status.version)?;
    writeln!(stdout, "  uptime:    {}s", status.uptime_secs)?;
    writeln!(stdout, "  clients:   {}", status.attached_clients)?;
    writeln!(stdout, "  sessions:  {}", status.live_sessions)?;
    for s in &sessions.sessions {
        let title = s.title.as_deref().unwrap_or("(untitled)");
        writeln!(
            stdout,
            "    - {} [{}] ({}, {} client(s)) {}",
            s.session_id, s.state, s.model, s.attached_clients, title
        )?;
    }
    Ok(())
}

async fn handle_daemon_stream_frame(
    client: &mut DaemonClient,
    frame: DaemonFrame,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    wrote_text: &mut bool,
    ends_with_newline: &mut bool,
    observer: bool,
) -> Result<()> {
    match frame {
        DaemonFrame::Notification(notification) if notification.method == "session/update" => {
            let Some(update) = notification.params.as_ref().and_then(|p| p.get("update")) else {
                return Ok(());
            };
            match update.get("sessionUpdate").and_then(Value::as_str) {
                Some("agent_message_chunk") => {
                    if let Some(text) = update
                        .get("content")
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        write!(stdout, "{text}")?;
                        stdout.flush()?;
                        *wrote_text = true;
                        *ends_with_newline = text.ends_with('\n');
                    }
                }
                Some("tool_call") => {
                    if *wrote_text && !*ends_with_newline {
                        writeln!(stdout)?;
                        *ends_with_newline = true;
                    }
                    let name = update.get("name").and_then(Value::as_str).unwrap_or("tool");
                    writeln!(stderr, "[tool] {name}")?;
                }
                Some("tool_call_update")
                    if update.get("status").and_then(Value::as_str) == Some("failed") =>
                {
                    let title = update
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let raw = update
                        .get("rawOutput")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    writeln!(stderr, "[tool:error] {title}: {raw}")?;
                }
                _ => {}
            }
        }

        DaemonFrame::Request(req) if req.method == "session/request_permission" => {
            if !observer && let Some(id) = req.id {
                let title = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("toolCall"))
                    .and_then(|tc| tc.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                writeln!(
                    stderr,
                    "[permission] auto-denying non-interactive prompt: {title}"
                )?;
                client
                    .send_response(
                        id,
                        json!({
                            "outcome": {
                                "outcome": "selected",
                                "optionId": "reject_once",
                            }
                        }),
                    )
                    .await?;
            }
        }

        DaemonFrame::Request(_) | DaemonFrame::Notification(_) | DaemonFrame::Response(_) => {}
    }
    Ok(())
}

fn build_daemon_start_args(
    config_path: Option<&Path>,
    session_db: Option<&Path>,
    no_session: bool,
    trust: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(path) = config_path {
        args.push("--config".to_owned());
        args.push(path.display().to_string());
    }
    if let Some(path) = session_db {
        args.push("--session-db".to_owned());
        args.push(path.display().to_string());
    }
    if no_session {
        args.push("--no-session".to_owned());
    }
    if trust {
        args.push("--trust".to_owned());
    }
    args
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use clap::Parser as _;
    use indoc::indoc;
    use ox_core::permissions::SessionMode as PermissionMode;
    use ox_core::plugin::PluginConfig;
    use ox_jsonrpc::unix::bind_private_unix_listener;
    use ox_jsonrpc::{LineReader, Response, write_message};
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        DaemonCommand, DaemonOverrideMode, load_daemon_and_attachment_config_from,
        partition_daemon_session_plugins, stop_daemon_with_timeout,
        validate_daemon_client_overrides,
    };
    use crate::{Cli, Command, ProviderArgs, SessionStorageArgs, WorkspaceArgs};

    #[test]
    fn load_daemon_and_attachment_config_reads_config_d_without_config_toml() {
        let dir = TempDir::new().expect("tempdir");
        let config_d = dir.path().join("config.d");
        std::fs::create_dir_all(&config_d).expect("create config.d");
        std::fs::write(
            config_d.join("10-daemon.toml"),
            indoc! {r#"
                [daemon]
                enabled = true
                socket_path = "/tmp/custom-ox.sock"

                [attachments]
                max_bytes = 2048
            "#},
        )
        .expect("write drop-in config");

        let missing_config_toml = dir.path().join("config.toml");
        let (daemon_cfg, max_bytes) =
            load_daemon_and_attachment_config_from(None, Some(missing_config_toml))
                .expect("load config.d drop-in");
        assert!(daemon_cfg.enabled);
        assert_eq!(
            daemon_cfg.socket_path,
            Some(PathBuf::from("/tmp/custom-ox.sock"))
        );
        assert_eq!(max_bytes, 2048);
    }

    #[test]
    fn cli_parses_run_daemon_mode_and_daemon_config_flags() {
        let run = Cli::try_parse_from(["ox", "run", "--daemon", "--mode", "plan", "-p", "hi"])
            .expect("parse ox run --daemon --mode plan");
        assert!(matches!(
            run.command,
            Some(Command::Run(ref args))
                if args.daemon && args.workspace.mode == Some(PermissionMode::Plan)
        ));

        let stop = Cli::try_parse_from(["ox", "daemon", "stop", "--config", "/tmp/ox.toml"])
            .expect("parse ox daemon stop --config");
        assert!(matches!(
            stop.command,
            Some(Command::Daemon {
                action: DaemonCommand::Stop { force: false },
                config: Some(ref path),
                ..
            }) if path == &PathBuf::from("/tmp/ox.toml")
        ));

        let status = Cli::try_parse_from(["ox", "daemon", "--config", "/tmp/ox.toml", "status"])
            .expect("parse ox daemon --config status");
        assert!(matches!(
            status.command,
            Some(Command::Daemon {
                action: DaemonCommand::Status { json: false },
                config: Some(ref path),
                ..
            }) if path == &PathBuf::from("/tmp/ox.toml")
        ));
    }

    #[test]
    fn validate_daemon_client_overrides_enforces_run_and_acp_bridge_rules() {
        let storage = SessionStorageArgs::default();
        let mut ws = WorkspaceArgs {
            provider: ProviderArgs {
                model: Some("fast".to_owned()),
                ..ProviderArgs::default()
            },
            cwd: Some(PathBuf::from("/tmp")),
            max_turns: None,
            trust: false,
            mode: Some(PermissionMode::Plan),
        };
        validate_daemon_client_overrides(&ws, &storage, DaemonOverrideMode::Run)
            .expect("run mode allows cwd, model, and mode");

        let acp_err =
            validate_daemon_client_overrides(&ws, &storage, DaemonOverrideMode::AcpBridge)
                .expect_err("acp bridge rejects cwd, model, and mode");
        let acp_msg = acp_err.to_string();
        assert!(acp_msg.contains("--cwd"));
        assert!(acp_msg.contains("--model"));
        assert!(acp_msg.contains("--mode"));

        // `--trust` is rejected in both run and ACP bridge modes to avoid widening daemon trust.
        ws.trust = true;
        for mode in [DaemonOverrideMode::Run, DaemonOverrideMode::AcpBridge] {
            let err = validate_daemon_client_overrides(&ws, &storage, mode)
                .expect_err("daemon client mode must reject --trust");
            let msg = err.to_string();
            assert!(msg.contains("--trust"), "{msg}");
            assert!(msg.contains("trusted.toml"), "{msg}");
            assert!(msg.contains("--no-daemon"), "{msg}");
        }
        ws.trust = false;

        // `--config`, `--session-db`, and `--no-session` are daemon-startup-only flags.
        let mut cfg_ws = WorkspaceArgs::default();
        cfg_ws.provider.config = Some(PathBuf::from("/tmp/ox.toml"));
        let custom_storage = SessionStorageArgs {
            no_session: true,
            session_db: Some(PathBuf::from("/tmp/sessions.db")),
        };
        for mode in [DaemonOverrideMode::Run, DaemonOverrideMode::AcpBridge] {
            let err = validate_daemon_client_overrides(&cfg_ws, &custom_storage, mode)
                .expect_err("daemon client mode must reject startup-only overrides");
            let msg = err.to_string();
            assert!(msg.contains("--config"), "{msg}");
            assert!(msg.contains("--session-db"), "{msg}");
            assert!(msg.contains("--no-session"), "{msg}");
            assert!(msg.contains("ox daemon start"), "{msg}");
        }

        ws.provider.profile = Some("reviewer".to_owned());
        ws.max_turns = Some(5);
        let run_err = validate_daemon_client_overrides(&ws, &storage, DaemonOverrideMode::Run)
            .expect_err("run mode rejects profile and max-turns");
        let run_msg = run_err.to_string();
        assert!(run_msg.contains("--profile"));
        assert!(run_msg.contains("--max-turns"));
    }

    #[test]
    fn partition_daemon_session_plugins_respects_disabled_and_overridden_global_plugins() {
        let make_plugin = |name: &str, config: serde_json::Value| PluginConfig {
            name: name.to_owned(),
            command: vec![format!("ox-plugin-{name}")],
            enabled: Some(true),
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config,
        };

        let base_compaction = make_plugin("compaction", serde_json::Value::Null);
        let base_stats = make_plugin("stats", serde_json::Value::Null);
        let base_memory = make_plugin("memory", serde_json::Value::Null);
        let base_globals = vec![
            (base_compaction.clone(), "global-compaction"),
            (base_stats, "global-stats"),
            (base_memory, "global-memory"),
        ];

        // Workspace keeps compaction unchanged, overrides stats config, disables memory (omitted
        // by resolve_effective_plugins), and includes workspace-scoped tools.
        let overridden_stats = make_plugin("stats", json!({ "db_path": "/custom/stats.db" }));
        let tools = make_plugin("tools", serde_json::Value::Null);
        let effective = vec![base_compaction, overridden_stats.clone(), tools.clone()];

        let (shared, pooled) = partition_daemon_session_plugins(&effective, &base_globals);
        assert_eq!(shared, vec!["global-compaction"]);
        assert_eq!(pooled, vec![overridden_stats, tools]);
    }

    #[tokio::test]
    async fn stop_daemon_with_timeout_errors_when_socket_remains_live() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("stuck.sock");
        let (listener, _guard) = bind_private_unix_listener(&sock_path).expect("bind mock daemon");

        let server = tokio::spawn(async move {
            // Accept the shutdown RPC, reply ok, then keep accepting connections so the socket
            // stays live past the timeout.
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = LineReader::new(read_half);
                if let Ok(Some(line)) = reader.read_line().await
                    && let Ok(req) = ox_jsonrpc::parse_request(&line)
                    && let Some(id) = req.id
                {
                    _ = write_message(&mut write_half, &Response::ok(id, json!({ "ok": true })))
                        .await;
                }
            }
            while listener.accept().await.is_ok() {}
        });

        let mut out = Vec::new();
        let err = stop_daemon_with_timeout(&sock_path, false, Duration::from_millis(80), &mut out)
            .await
            .expect_err("stuck daemon must time out");
        assert!(err.to_string().contains("timed out waiting for ox daemon"));
        server.abort();
    }
}
