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
    AcpConfig, AcpSession, AcpSessionRequest, SessionFactory, SessionHost, SessionHostConfig,
};
use ox_core::agent::CancellationToken;
use ox_core::attachments::load_attachment_from_path;
use ox_core::client::build_wire;
use ox_core::config::Config;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::AttachmentSource;
use ox_core::plugin::PluginClient;
use ox_core::session::SessionStore;
use ox_core::trust::TrustDecision;
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonConfig, DaemonFrame, DaemonServer, DaemonServerConfig,
    WorkspacePool, WorkspacePoolKey, resolve_socket_path, spawn_detached_daemon,
    wait_for_daemon_connect,
};
use ox_jsonrpc::LineReader;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};

use crate::interactive::acp::AcpSessionFactory;
use crate::runtime::{resolve_default_config_path, resolve_provider, resolve_workdir};
use crate::sessions::{SessionMode, open_shared_session_store};
use crate::workspace::{
    PluginSpawnInputs, ResolveWorkspaceOptions, WorkspacePlugins, WorkspaceRuntime,
    inject_tools_sandbox_config, is_daemon_global_plugin, resolve_effective_plugins,
    resolve_workspace_trust, shutdown_plugins, spawn_plugins_and_hooks, start_peer_session_handle,
};
use crate::{ProviderArgs, RunArgs, WorkspaceArgs};

const DAEMON_START_WAIT: Duration = Duration::from_secs(5);
const DAEMON_STOP_WAIT: Duration = Duration::from_secs(5);

/// Subcommands for `ox daemon`.
#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the local session host daemon.
    Start {
        /// Run in the foreground instead of detaching (for systemd / launchd / debugging).
        #[arg(long)]
        foreground: bool,
        /// Internal flag set when transparently auto-started by a client; enables idle shutdown.
        #[arg(long, hide = true)]
        auto_started: bool,
        /// Path to an `ox` TOML configuration file.
        #[arg(long, env = "OX_CONFIG")]
        config: Option<PathBuf>,
        /// Override the SQLite session database path.
        #[arg(long)]
        session_db: Option<PathBuf>,
        /// Run without persisting sessions to SQLite.
        #[arg(long)]
        no_session: bool,
        /// Trust working directories when creating sessions.
        #[arg(long)]
        trust: bool,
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
        /// Path to an `ox` TOML configuration file.
        #[arg(long, env = "OX_CONFIG")]
        config: Option<PathBuf>,
        /// Override the SQLite session database path.
        #[arg(long)]
        session_db: Option<PathBuf>,
        /// Run without persisting sessions to SQLite.
        #[arg(long)]
        no_session: bool,
        /// Trust working directories when creating sessions.
        #[arg(long)]
        trust: bool,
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
    mut stdout: impl Write,
) -> Result<()> {
    match action {
        DaemonCommand::Start {
            foreground,
            auto_started,
            config,
            session_db,
            no_session,
            trust,
        } => {
            let daemon_cfg = load_daemon_config(config.as_deref())?;
            let socket_path =
                resolve_socket_path(socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
            if foreground {
                run_daemon_foreground(
                    socket_path,
                    auto_started,
                    daemon_cfg,
                    config,
                    session_db,
                    no_session,
                    trust,
                )
                .await
            } else {
                start_daemon_background(
                    &socket_path,
                    config.as_deref(),
                    session_db.as_deref(),
                    no_session,
                    trust,
                    &mut stdout,
                )
                .await
            }
        }

        DaemonCommand::Stop { force } => {
            let daemon_cfg = load_daemon_config(None)?;
            let socket_path =
                resolve_socket_path(socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
            stop_daemon(&socket_path, force, &mut stdout).await
        }

        DaemonCommand::Status { json } => {
            let daemon_cfg = load_daemon_config(None)?;
            let socket_path =
                resolve_socket_path(socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
            print_daemon_status(&socket_path, json, &mut stdout).await
        }

        DaemonCommand::Restart {
            config,
            session_db,
            no_session,
            trust,
        } => {
            let daemon_cfg = load_daemon_config(config.as_deref())?;
            let socket_path =
                resolve_socket_path(socket.as_deref(), daemon_cfg.socket_path.as_deref())?;
            let mut sink = std::io::sink();
            _ = stop_daemon(&socket_path, false, &mut sink).await;
            start_daemon_background(
                &socket_path,
                config.as_deref(),
                session_db.as_deref(),
                no_session,
                trust,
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
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
    let extra_args = build_autostart_args(
        args.workspace.provider.config.as_deref(),
        args.session.storage.session_db.as_deref(),
        args.session.storage.no_session,
        args.workspace.trust,
    );
    let mut client = DaemonClient::connect_or_autostart(socket_path, None, &extra_args).await?;
    _ = client.initialize(None).await?;

    let workdir = resolve_workdir(args.workspace.cwd.clone())?;
    let session_id =
        open_or_create_daemon_session(&mut client, args.session.to_mode(), &workdir, &mut stderr)
            .await?;
    let prompt_blocks = build_daemon_prompt_blocks(&args.prompt, &args.attach)?;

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

async fn open_or_create_daemon_session(
    client: &mut DaemonClient,
    session_mode: Option<SessionMode>,
    workdir: &Path,
    stderr: &mut impl Write,
) -> Result<String> {
    let cwd = workdir.display().to_string();
    match session_mode {
        Some(SessionMode::Resume(id)) => {
            _ = client
                .call("session/resume", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            writeln!(stderr, "[session] resumed {id}")?;
            Ok(id)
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
            Ok(new_id)
        }
        _ => {
            let res = client.call("session/new", json!({ "cwd": cwd })).await?;
            Ok(res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
                .to_owned())
        }
    }
}

fn build_daemon_prompt_blocks(prompt: &str, attach: &[PathBuf]) -> Result<Vec<Value>> {
    let mut blocks = vec![json!({ "type": "text", "text": prompt })];
    for attach_path in attach {
        let block =
            load_attachment_from_path(attach_path, ox_core::config::DEFAULT_MAX_ATTACHMENT_BYTES)?;
        if let ox_core::message::ContentBlock::Attachment {
            media_type,
            source: AttachmentSource::Base64 { data },
            ..
        } = block
        {
            if media_type.starts_with("image/") {
                blocks.push(json!({ "type": "image", "data": data, "mimeType": media_type }));
            } else if media_type.starts_with("audio/") {
                blocks.push(json!({ "type": "audio", "data": data, "mimeType": media_type }));
            }
        }
    }
    Ok(blocks)
}

/// Runs `ox acp --daemon`: a thin stdio <-> Unix-socket NDJSON-RPC 2.0 bridge.
///
/// Client EOF or `shutdown` closes only this client connection on the daemon without killing live
/// hosted sessions.
pub(crate) async fn run_acp_daemon_bridge(
    socket_path: &Path,
    config_path: Option<&Path>,
    session_db: Option<&Path>,
    no_session: bool,
) -> Result<()> {
    let extra_args = build_autostart_args(config_path, session_db, no_session, false);
    // Ensure the daemon is running (auto-starting if needed), then open a raw Unix stream for
    // zero-copy line-by-line JSON-RPC bridging.
    let probe = DaemonClient::connect_or_autostart(socket_path, None, &extra_args).await?;
    drop(probe);

    let stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "failed to connect to ox daemon socket {}",
            socket_path.display()
        )
    })?;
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
    let mut stdin_reader = LineReader::new(BufReader::new(stdin));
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
    };
    let base_ws = WorkspaceRuntime::resolve(
        &base_workspace_args,
        resolve_default_config_path(),
        ResolveWorkspaceOptions {
            interactive: false,
            clear_reasoning_effort: true,
        },
    )
    .await?;

    let acp_cfg = AcpConfig::from_table(&base_ws.runtime.acp)?;
    let session_store = open_shared_session_store(!no_session, session_db.clone())?;

    // Start daemon-global plugins (`compaction`, `stats`, `memory`) once for the entire daemon.
    let global_plugin_configs: Vec<_> = base_ws
        .runtime
        .extensions
        .plugins
        .iter()
        .filter(|p| is_daemon_global_plugin(&p.name))
        .cloned()
        .collect();
    let (_global_cb, _global_hooks, global_plugins) = spawn_plugins_and_hooks(PluginSpawnInputs {
        workdir: &base_ws.workdir,
        plugins: &global_plugin_configs,
        hooks: Vec::new(),
        wire: &base_ws.wire,
        wire_model: &base_ws.runtime.model.wire_model,
        model_resolver: None,
        hint_tx: None,
        lifecycle_tx: None,
        task_event_tx: None,
    })
    .await?;

    let workspace_pool = Arc::new(WorkspacePool::<PooledWorkspace>::new());
    let factory = Arc::new(DaemonSessionFactory {
        base_config_path: config_path,
        session_store: session_store.clone(),
        session_db,
        trust_flag,
        global_plugins: global_plugins.clone(),
        workspace_pool: Arc::clone(&workspace_pool),
    });

    let mut host_config =
        SessionHostConfig::daemon(base_ws.runtime.extensions.attachments.max_bytes);
    host_config.proxy_client_capabilities = acp_cfg.proxy_client_capabilities;
    host_config.session_store = session_store;
    host_config.detached_permission_policy = daemon_cfg.to_acp_detached_policy();

    let host = SessionHost::new(host_config, factory);
    let shutdown = CancellationToken::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_shutdown.cancel();
    });

    let idle_timeout = auto_started
        .then(|| daemon_cfg.idle_timeout())
        .filter(|d| !d.is_zero());
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path,
            auto_started,
            idle_timeout,
            shutdown,
        },
        host,
    );

    let run_res = server.run().await;

    // Tear down all pooled workspace plugins and daemon-global plugins cleanly.
    for pooled in workspace_pool.drain_all() {
        shutdown_plugins(&pooled.workspace_clients).await;
    }
    shutdown_plugins(&global_plugins).await;
    run_res
}

struct PooledWorkspace {
    workspace_clients: Vec<Arc<PluginClient>>,
    host_callback: Arc<crate::workspace::WorkspaceHostCallback>,
    hook_runner: ox_core::hooks::HookRunner,
}

struct DaemonSessionFactory {
    base_config_path: Option<PathBuf>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    trust_flag: bool,
    global_plugins: Vec<Arc<PluginClient>>,
    workspace_pool: Arc<WorkspacePool<PooledWorkspace>>,
}

#[async_trait]
impl SessionFactory for DaemonSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let workdir = resolve_workdir(req.cwd.clone())?;
        let canonical_workdir = std::fs::canonicalize(&workdir).unwrap_or_else(|_| workdir.clone());
        let trust = resolve_workspace_trust(&canonical_workdir, self.trust_flag, false);
        let project_root = (trust == TrustDecision::Allowed).then_some(canonical_workdir.as_path());

        let provider_args = ProviderArgs {
            config: self.base_config_path.clone(),
            ..ProviderArgs::default()
        };
        let mut lookup = provider_args.to_lookup(project_root);
        lookup.default_config_path = resolve_default_config_path();
        let mut runtime = resolve_provider(lookup).await?;
        runtime.extensions.plugins =
            resolve_effective_plugins(&runtime.extensions.plugins, &canonical_workdir, trust);
        let ox_bin = std::env::current_exe().ok();
        inject_tools_sandbox_config(
            &mut runtime.extensions.plugins,
            &runtime.extensions.sandbox,
            &canonical_workdir,
            ox_bin.as_deref(),
        )?;

        let workspace_plugin_configs: Vec<_> = runtime
            .extensions
            .plugins
            .iter()
            .filter(|p| !is_daemon_global_plugin(&p.name))
            .cloned()
            .collect();
        let sandbox_spec = runtime.extensions.sandbox.resolve(&canonical_workdir);
        let pool_key = WorkspacePoolKey::new(
            canonical_workdir.clone(),
            trust,
            &sandbox_spec,
            &workspace_plugin_configs,
        )?;

        let wire = build_wire(runtime.model.provider.clone())?;
        let model_resolver = runtime.build_model_resolver(Arc::clone(&wire), None);
        let global_plugins = self.global_plugins.clone();
        let hooks = runtime.extensions.hooks.clone();
        let wire_for_pool = Arc::clone(&wire);
        let wire_model_for_pool = runtime.model.wire_model.clone();
        let workdir_for_pool = canonical_workdir.clone();

        let lease = self
            .workspace_pool
            .acquire(pool_key, move || async move {
                let (host_callback, hook_runner, workspace_clients) =
                    spawn_plugins_and_hooks(PluginSpawnInputs {
                        workdir: &workdir_for_pool,
                        plugins: &workspace_plugin_configs,
                        hooks,
                        wire: &wire_for_pool,
                        wire_model: &wire_model_for_pool,
                        model_resolver: Some(model_resolver),
                        hint_tx: None,
                        lifecycle_tx: None,
                        task_event_tx: None,
                    })
                    .await?;
                Ok(PooledWorkspace {
                    workspace_clients,
                    host_callback,
                    hook_runner,
                })
            })
            .await?;

        let mut combined_clients =
            Vec::with_capacity(global_plugins.len() + lease.get().workspace_clients.len());
        combined_clients.extend(global_plugins);
        combined_clients.extend(lease.get().workspace_clients.iter().cloned());
        let acp_factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: canonical_workdir.clone(),
                trust,
                runtime,
                wire,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&lease.get().host_callback),
                hook_runner: lease.get().hook_runner.clone(),
                clients: combined_clients,
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: self.session_store.clone(),
            session_db: self.session_db.clone(),
            explicit_config: self.base_config_path.clone(),
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: self.trust_flag,
        };

        let peer_session_id = req.session_id.clone();
        let mut session = acp_factory.create_session(req).await?;
        session = attach_peer_registry_handle(session, peer_session_id, canonical_workdir);

        // Keep the workspace pool lease alive for the lifetime of this session.
        let lease_holder = Arc::new(Mutex::new(Some(lease)));
        Ok(session.with_on_shutdown(move || async move {
            if let Ok(mut guard) = lease_holder.lock() {
                _ = guard.take();
            }
        }))
    }
}

fn attach_peer_registry_handle(
    mut session: AcpSession,
    peer_session_id: String,
    canonical_workdir: PathBuf,
) -> AcpSession {
    // Register in PeerRegistry so daemon and standalone `--no-daemon` sessions interoperate.
    let peer_mailbox = Arc::new(AgentMailbox::new());
    let (peer_tx, _peer_rx) = ox_core::agent::steering_channel();
    _ = peer_mailbox.register(ROOT_PEER_ID, peer_tx);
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

    let extra_args = build_autostart_args(config_path, session_db, no_session, trust);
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

    let deadline = tokio::time::Instant::now() + DAEMON_STOP_WAIT;
    while tokio::time::Instant::now() < deadline {
        if DaemonClient::connect(socket_path).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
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

pub(crate) fn load_daemon_config(explicit_config: Option<&Path>) -> Result<DaemonConfig> {
    let loaded = if let Some(path) = explicit_config {
        Config::load_from_file(path)?
    } else if let Some(default_path) = resolve_default_config_path() {
        if default_path.is_file() {
            Config::load_from_file(&default_path)?
        } else {
            return Ok(DaemonConfig::default());
        }
    } else {
        return Ok(DaemonConfig::default());
    };
    DaemonConfig::from_table(&loaded.config.daemon)
}

fn build_autostart_args(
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

async fn wait_for_shutdown_signal() {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::select! {
        _ = ctrl_c => {}
        () = async {
            match sigterm.as_mut() {
                Some(stream) => {
                    _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}
