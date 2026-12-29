//! `ox daemon`, `ox attach`, `ox run --daemon`, and `ox acp --daemon` CLI handlers and runtime
//! wiring.

use std::io::{ErrorKind, IsTerminal as _, Write};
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
use ox_core::session::SessionStore;
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonConfig, DaemonFrame, DaemonMode, DaemonServer,
    DaemonServerConfig, OX_NO_DAEMON_ENV, resolve_socket_path, spawn_detached_daemon,
    wait_for_daemon_connect,
};
use ox_jsonrpc::LineReader;
use ox_sys::env::{env_flag_enabled_from, is_ci_from};
use ox_sys::fs::collapse_tilde;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::interactive::acp::{AcpSessionOptions, create_session_for_workspace};
use crate::runtime::{
    resolve_config_source, resolve_default_config_path, resolve_workdir, wait_for_shutdown_signal,
};
use crate::sessions::{SessionMode, open_shared_session_store};
use crate::workspace::{
    PooledWorkspacePlugins, ResolveWorkspaceOptions, SessionPluginLease, WorkspaceRuntime,
    start_peer_session_handle,
};
use crate::{DaemonFlags, ProviderArgs, RunArgs, SessionStorageArgs, WorkspaceArgs};

const DAEMON_START_WAIT: Duration = Duration::from_secs(10);
const DAEMON_STOP_WAIT: Duration = Duration::from_secs(5);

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

/// Flags for `ox attach [session-id]`.
#[derive(Debug, Args)]
pub(crate) struct AttachArgs {
    /// Identifier of a live daemon session to attach to (auto-selects when exactly one is live).
    pub(crate) session_id: Option<String>,
    /// Attach as a read-only observer (do not receive permission or elicitation prompts).
    #[arg(long)]
    pub(crate) observer: bool,
    /// Stream raw text output to stdout instead of launching the interactive TUI.
    #[arg(long)]
    pub(crate) raw: bool,
    /// Path to the daemon Unix domain socket.
    #[arg(long, env = "OX_DAEMON_SOCKET", value_name = "PATH")]
    pub(crate) socket: Option<PathBuf>,
    /// Path to an `ox` TOML configuration file (populated from the top-level `--config` flag).
    #[arg(skip)]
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

/// Attaches to an existing live daemon session, launching the interactive TUI when stdin and
/// stdout are TTYs (unless `--raw` is passed) or streaming raw updates otherwise.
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

    let session_id = resolve_attach_session_id(&mut client, args.session_id).await?;

    let mode = if args.observer {
        DaemonAttachMode::Observer
    } else {
        DaemonAttachMode::Interactive
    };

    if !args.raw && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let workdir = resolve_workdir(None)?;
        let app = crate::interactive::build_daemon_tui_app(
            args.config.as_deref(),
            &workdir,
            None,
            true,
            args.observer,
            false,
        )?;
        let options = ox_tui::DaemonTuiOptions {
            cwd: workdir,
            startup: ox_tui::DaemonSessionStartup::Attach {
                session_id: session_id.clone(),
                mode,
            },
            initial_model: None,
            initial_effort: None,
            initial_mode: None,
            untrusted: false,
        };
        let exit = Box::pin(ox_tui::run_tui_daemon(client, options, app)).await?;
        if let Some(notice) = exit.detach_notice() {
            writeln!(stderr, "{notice}")?;
        }
        return Ok(());
    }

    _ = client.initialize(None).await?;

    let attached = client.attach(&session_id, mode, None).await?;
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
                _ = client.detach(&session_id).await;
                _ = client.close_connection().await;
                writeln!(stderr, "[daemon] detached from {session_id}")?;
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

async fn resolve_attach_session_id(
    client: &mut DaemonClient,
    session_id: Option<String>,
) -> Result<String> {
    if let Some(id) = session_id {
        return Ok(id);
    }
    let listed = client.list_sessions(None).await?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match listed.sessions.as_slice() {
        [] => {
            bail!("no live daemon sessions to attach to (start one with `ox` or `ox run --detach`)")
        }
        [only] => Ok(only.session_id.clone()),
        many => {
            let mut lines = vec![
                "multiple live daemon sessions found; specify one with `ox attach <session-id>`:"
                    .to_owned(),
            ];
            for s in many {
                let cwd = collapse_tilde(Path::new(&s.cwd), home.as_deref());
                let cwd = cwd.display();
                let title = s.title.as_deref().unwrap_or("(untitled)");
                let session_id = &s.session_id;
                let state = &s.state;
                lines.push(format!("  - {session_id} [{state}] {cwd} ({title})"));
            }
            bail!("{}", lines.join("\n"));
        }
    }
}

/// Runs `ox run` through the local session host daemon (supporting `--detach`).
pub(crate) async fn run_headless_via_daemon(
    args: RunArgs,
    socket_path: &Path,
    attachment_max_bytes: usize,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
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
    Chat,
    Run,
    AcpBridge,
}

#[derive(Debug)]
pub(crate) struct DaemonClientTarget {
    pub(crate) socket_path: PathBuf,
    pub(crate) attachment_max_bytes: usize,
    strict: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct DaemonClientTargetRequest<'a> {
    pub(crate) flags: &'a DaemonFlags,
    pub(crate) detach: bool,
    pub(crate) workspace: &'a WorkspaceArgs,
    pub(crate) storage: &'a SessionStorageArgs,
    pub(crate) config_from_cli: bool,
    pub(crate) mode: DaemonOverrideMode,
}

pub(crate) async fn resolve_daemon_client_target(
    req: DaemonClientTargetRequest<'_>,
) -> Result<Option<DaemonClientTarget>> {
    let Some(target) =
        resolve_daemon_client_target_with(req, resolve_default_config_path(), |var| {
            std::env::var(var).ok()
        })?
    else {
        return Ok(None);
    };

    if !req.config_from_cli
        && let Some(requested_config) = req.workspace.provider.config.as_deref()
        && !resolve_daemon_config_mismatch(
            &target.socket_path,
            requested_config,
            target.strict,
            &mut std::io::stderr(),
        )
        .await?
    {
        return Ok(None);
    }

    Ok(Some(target))
}

fn resolve_daemon_client_target_with(
    req: DaemonClientTargetRequest<'_>,
    default_config_path: Option<PathBuf>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<DaemonClientTarget>> {
    let no_daemon_env = env_flag_enabled_from(OX_NO_DAEMON_ENV, &env_lookup);
    if !req.flags.daemon && (req.flags.no_daemon || no_daemon_env) {
        if req.detach {
            if req.flags.no_daemon {
                bail!("--detach cannot be used with --no-daemon");
            }
            bail!(
                "--detach requires `ox daemon`, which is disabled by {OX_NO_DAEMON_ENV} \
                 (pass --daemon to override)"
            );
        }
        return Ok(None);
    }

    let force_daemon = req.flags.daemon || req.detach;
    if force_daemon {
        validate_daemon_client_overrides(
            req.workspace,
            req.storage,
            req.config_from_cli,
            req.mode,
        )?;
    }

    let (daemon_cfg, attachment_max_bytes) = load_daemon_and_attachment_config_from(
        req.workspace.provider.config.as_deref(),
        default_config_path,
    )?;

    if !force_daemon {
        match daemon_cfg.enabled {
            DaemonMode::Disabled => return Ok(None),
            DaemonMode::Enabled => {
                validate_daemon_client_overrides(
                    req.workspace,
                    req.storage,
                    req.config_from_cli,
                    req.mode,
                )?;
            }
            DaemonMode::Auto => {
                if is_ci_from(&env_lookup)
                    || req.mode == DaemonOverrideMode::AcpBridge
                    || find_daemon_client_override_conflict(
                        req.workspace,
                        req.storage,
                        req.config_from_cli,
                        req.mode,
                    )
                    .is_some()
                {
                    return Ok(None);
                }
            }
        }
    }

    let socket_path = resolve_socket_path(
        req.flags.socket.as_deref(),
        daemon_cfg.socket_path.as_deref(),
    )?;
    let strict = force_daemon || daemon_cfg.enabled == DaemonMode::Enabled;
    Ok(Some(DaemonClientTarget {
        socket_path,
        attachment_max_bytes,
        strict,
    }))
}

async fn resolve_daemon_config_mismatch(
    socket_path: &Path,
    requested_config: &Path,
    strict: bool,
    stderr: &mut impl Write,
) -> Result<bool> {
    let Some(mut client) = try_connect_daemon(socket_path).await? else {
        return Ok(true);
    };

    let status = client.status().await?;
    _ = client.close_connection().await;

    let requested = canonicalize_or_keep(requested_config);
    let daemon_config = status
        .config_path
        .as_deref()
        .map(|path| canonicalize_or_keep(Path::new(path)));
    if daemon_config.as_deref() == Some(requested.as_path()) {
        return Ok(true);
    }

    let requested_display = requested.display();
    let daemon_desc = daemon_config
        .as_ref()
        .map_or_else(|| "no config file".to_owned(), |p| p.display().to_string());
    if strict {
        bail!(
            "running ox daemon uses {daemon_desc}, which differs from OX_CONFIG ({requested_display}) \
             (restart with `ox daemon restart --config {requested_display}` or pass --no-daemon to run standalone)"
        );
    }

    _ = writeln!(
        stderr,
        "warning: running ox daemon uses {daemon_desc}, which differs from OX_CONFIG ({requested_display}). Running standalone."
    );
    Ok(false)
}

async fn try_connect_daemon(socket_path: &Path) -> Result<Option<DaemonClient>> {
    match DaemonClient::connect(socket_path).await {
        Ok(client) => Ok(Some(client)),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to connect to ox daemon at {}",
                socket_path.display()
            )
        }),
    }
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

enum DaemonOverrideConflict {
    Trust,
    StartupOnly(Vec<&'static str>),
    Unsupported(Vec<&'static str>),
}

pub(crate) fn validate_daemon_client_overrides(
    workspace: &WorkspaceArgs,
    storage: &SessionStorageArgs,
    config_from_cli: bool,
    mode: DaemonOverrideMode,
) -> Result<()> {
    let Some(conflict) =
        find_daemon_client_override_conflict(workspace, storage, config_from_cli, mode)
    else {
        return Ok(());
    };
    let context = match mode {
        DaemonOverrideMode::Chat => "in interactive daemon mode",
        DaemonOverrideMode::Run => "per run in daemon mode",
        DaemonOverrideMode::AcpBridge => "in ACP daemon bridge mode",
    };

    match conflict {
        DaemonOverrideConflict::Trust => bail!(
            "--trust cannot be passed {context} because it would widen trust across the shared daemon \
             (add the directory to $XDG_STATE_HOME/ox/trusted.toml, start the daemon explicitly with \
             `ox daemon start --trust`, or pass --no-daemon to run standalone)"
        ),
        DaemonOverrideConflict::StartupOnly(flags) => {
            let flags = flags.join(", ");
            bail!(
                "{flags} cannot be overridden {context} \
                 (configure them on `ox daemon start` / `ox daemon restart`, or pass --no-daemon to run standalone)"
            );
        }
        DaemonOverrideConflict::Unsupported(flags) => {
            let flags = flags.join(", ");
            bail!("{flags} cannot be overridden {context} (pass --no-daemon to run standalone)");
        }
    }
}

fn find_daemon_client_override_conflict(
    workspace: &WorkspaceArgs,
    storage: &SessionStorageArgs,
    config_from_cli: bool,
    mode: DaemonOverrideMode,
) -> Option<DaemonOverrideConflict> {
    if workspace.trust {
        return Some(DaemonOverrideConflict::Trust);
    }

    let mut daemon_startup_only = Vec::new();
    if config_from_cli && workspace.provider.config.is_some() {
        daemon_startup_only.push("--config");
    }
    if storage.session_db.is_some() {
        daemon_startup_only.push("--session-db");
    }
    if storage.no_session {
        daemon_startup_only.push("--no-session");
    }
    if !daemon_startup_only.is_empty() {
        return Some(DaemonOverrideConflict::StartupOnly(daemon_startup_only));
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
        return Some(DaemonOverrideConflict::Unsupported(unsupported));
    }
    None
}

async fn open_or_create_daemon_session(
    client: &mut DaemonClient,
    session_mode: Option<SessionMode>,
    workdir: &Path,
    stderr: &mut impl Write,
) -> Result<(String, bool)> {
    let cwd = workdir.display().to_string();
    let resolved = match session_mode {
        Some(SessionMode::Continue) => latest_session_id_for_cwd(client, &cwd)
            .await?
            .map(SessionMode::Resume),
        Some(SessionMode::ForkLatest) => {
            let latest_id = latest_session_id_for_cwd(client, &cwd)
                .await?
                .ok_or_else(|| anyhow!("no prior session found for {cwd} to fork"))?;
            Some(SessionMode::Fork(latest_id))
        }
        other => other,
    };

    match resolved {
        Some(SessionMode::Resume(id)) => {
            _ = client
                .call("session/resume", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            writeln!(stderr, "[session] resumed {id}")?;
            Ok((id, false))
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

    tokio::pin!(to_daemon);
    tokio::pin!(from_daemon);

    tokio::select! {
        res_out = &mut from_daemon => res_out,
        res_in = &mut to_daemon => {
            res_in?;
            from_daemon.await
        }
    }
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
    let default_config_path = resolve_default_config_path();
    let effective_config_path =
        resolve_config_source(config_path.clone(), default_config_path.clone())
            .map(|src| canonicalize_or_keep(src.path()));
    let base_ws = WorkspaceRuntime::resolve(
        &base_workspace_args,
        default_config_path,
        ResolveWorkspaceOptions {
            clear_reasoning_effort: true,
            ..ResolveWorkspaceOptions::default()
        },
    )
    .await?;

    let acp_cfg = AcpConfig::from_table(&base_ws.runtime.acp)?;
    let session_store = open_shared_session_store(!no_session, session_db.clone())?;

    let (plugin_lifecycle_tx, plugin_lifecycle_rx) = mpsc::unbounded_channel();
    let pooled_plugins =
        Arc::new(PooledWorkspacePlugins::start(&base_ws, plugin_lifecycle_tx).await?);

    let factory = Arc::new(DaemonSessionFactory {
        base_config_path: config_path,
        session_store: session_store.clone(),
        session_db,
        trust_flag,
        pooled_plugins: Arc::clone(&pooled_plugins),
    });

    let mut host_config =
        SessionHostConfig::daemon(base_ws.runtime.extensions.attachments.max_bytes);
    host_config.proxy_client_capabilities = acp_cfg.proxy_client_capabilities;
    host_config.session_store = session_store;
    host_config.detached_permission_policy = daemon_cfg.to_acp_detached_policy();
    host_config.plugin_lifecycle_rx = Some(plugin_lifecycle_rx);

    let host = SessionHost::new(host_config, factory);
    pooled_plugins.attach_session_host(&host);

    let shutdown = CancellationToken::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_shutdown.cancel();
    });

    let drain_task = pooled_plugins.spawn_drain_task(shutdown.clone());

    let idle_timeout = auto_started
        .then(|| daemon_cfg.idle_timeout())
        .filter(|d| !d.is_zero());
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path,
            config_path: effective_config_path,
            auto_started,
            idle_timeout,
            shutdown: shutdown.clone(),
        },
        host,
    );
    pooled_plugins.set_standing_state_sink(
        server.active_standing_hooks_counter(),
        server.activity_notify(),
    );

    server
        .run_with_cleanup(|| async {
            shutdown.cancel();
            _ = drain_task.await;
            pooled_plugins.shutdown().await;
        })
        .await
}

struct DaemonSessionFactory {
    base_config_path: Option<PathBuf>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    trust_flag: bool,
    pooled_plugins: Arc<PooledWorkspacePlugins>,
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
                clear_reasoning_effort: true,
                bundled_package_dirs: None,
                force_untrusted: req.untrusted,
            },
        )
        .await?;
        let canonical_workdir = canonicalize_or_keep(&ws.workdir);

        let SessionPluginLease {
            plugins,
            host_callbacks,
            lease,
        } = self
            .pooled_plugins
            .acquire_session_plugins(
                &ws,
                &canonical_workdir,
                ws.trust,
                &ws.runtime.extensions.plugins,
            )
            .await?;
        let options = AcpSessionOptions {
            session_store: self.session_store.as_ref(),
            session_db: self.session_db.as_deref(),
            explicit_config: self.base_config_path.as_deref(),
            explicit_system: None,
            cli_reasoning_effort: None,
            cli_mode: None,
            max_turns: None,
            trust_flag: self.trust_flag,
        };

        let peer_session_id = req.session_id.clone();
        let mut session =
            create_session_for_workspace(&ws, &plugins, options, req, host_callbacks).await?;
        session = attach_peer_registry_handle(session, peer_session_id, canonical_workdir);
        Ok(session.with_on_shutdown(move || async move {
            drop(lease);
        }))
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
    let Some(mut client) = try_connect_daemon(socket_path).await? else {
        writeln!(
            stdout,
            "ox daemon is not running ({})",
            socket_path.display()
        )?;
        return Ok(());
    };

    let deadline = tokio::time::Instant::now() + timeout;
    let daemon_pid = tokio::time::timeout_at(deadline, client.status())
        .await
        .ok()
        .and_then(Result::ok)
        .map(|status| status.pid)
        .filter(|&pid| pid != std::process::id());

    let Ok(shutdown_res) = tokio::time::timeout_at(deadline, client.shutdown(force)).await else {
        bail!(
            "timed out waiting for ox daemon at {} to stop (retry with --force)",
            socket_path.display()
        );
    };
    shutdown_res?;
    drop(client);

    let mut stopped = false;
    while tokio::time::Instant::now() < deadline {
        if DaemonClient::connect(socket_path).await.is_err()
            && daemon_pid.is_none_or(|pid| !ox_sys::process::is_pid_alive(pid))
        {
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
    let Some(mut client) = try_connect_daemon(socket_path).await? else {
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

    let home = std::env::var_os("HOME").map(PathBuf::from);
    writeln!(stdout, "ox daemon: running (pid {})", status.pid)?;
    writeln!(stdout, "  socket:    {}", status.socket_path)?;
    writeln!(stdout, "  version:   {}", status.version)?;
    writeln!(stdout, "  uptime:    {}", format_uptime(status.uptime_secs))?;
    writeln!(stdout, "  clients:   {}", status.attached_clients)?;
    writeln!(stdout, "  sessions:  {}", status.live_sessions)?;
    for s in &sessions.sessions {
        let cwd = collapse_tilde(Path::new(&s.cwd), home.as_deref());
        let cwd = cwd.display();
        let title = s.title.as_deref().unwrap_or("(untitled)");
        let session_id = &s.session_id;
        let state = &s.state;
        let model = &s.model;
        let clients = s.attached_clients;
        writeln!(
            stdout,
            "    - {session_id} [{state}] {cwd} ({model}, {clients} client(s)) {title}"
        )?;
    }
    Ok(())
}

fn format_uptime(secs: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;

    if secs < MINUTE {
        format!("{secs}s")
    } else if secs < HOUR {
        let mins = secs / MINUTE;
        let rem = secs % MINUTE;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else if secs < DAY {
        let hours = secs / HOUR;
        let mins = (secs % HOUR) / MINUTE;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    } else {
        let days = secs / DAY;
        let hours = (secs % DAY) / HOUR;
        if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {hours}h")
        }
    }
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
    use std::path::PathBuf;
    use std::time::Duration;

    use indoc::indoc;
    use ox_core::permissions::SessionMode as PermissionMode;
    use ox_core::test_support::TEST_MODEL;
    use ox_daemon::{DaemonClient, DaemonMode};
    use ox_jsonrpc::unix::bind_private_unix_listener;
    use ox_jsonrpc::{LineReader, Response, write_message};
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::UnixStream;

    use super::{
        DaemonClientTargetRequest, DaemonOverrideMode, bridge_stdio_to_unix, format_uptime,
        load_daemon_and_attachment_config_from, resolve_attach_session_id,
        resolve_daemon_client_target_with, stop_daemon_with_timeout,
        validate_daemon_client_overrides,
    };
    use crate::{DaemonFlags, ProviderArgs, SessionStorageArgs, WorkspaceArgs};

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
        assert_eq!(daemon_cfg.enabled, DaemonMode::Enabled);
        assert_eq!(
            daemon_cfg.socket_path,
            Some(PathBuf::from("/tmp/custom-ox.sock"))
        );
        assert_eq!(max_bytes, 2048);
    }

    #[test]
    fn resolve_daemon_client_target_auto_mode_handles_local_ci_env_acp_and_overrides() {
        let dir = TempDir::new().expect("tempdir");
        let sock = dir.path().join("d.sock");
        let flags = DaemonFlags {
            socket: Some(sock.clone()),
            ..DaemonFlags::default()
        };
        let ws = WorkspaceArgs::default();
        let storage = SessionStorageArgs::default();

        let resolve = |mode, workspace: &WorkspaceArgs, env_pair: Option<(&str, &str)>| {
            resolve_daemon_client_target_with(
                DaemonClientTargetRequest {
                    flags: &flags,
                    detach: false,
                    workspace,
                    storage: &storage,
                    config_from_cli: false,
                    mode,
                },
                None,
                |var| env_pair.and_then(|(k, v)| (k == var).then(|| v.to_owned())),
            )
            .expect("auto mode resolves")
        };

        assert_eq!(
            resolve(DaemonOverrideMode::Chat, &ws, None)
                .expect("chat auto enables daemon")
                .socket_path,
            sock
        );
        assert_eq!(
            resolve(DaemonOverrideMode::Run, &ws, None)
                .expect("run auto enables daemon")
                .socket_path,
            sock
        );
        assert!(resolve(DaemonOverrideMode::AcpBridge, &ws, None).is_none());
        assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("CI", "true"))).is_none());
        assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("OX_NO_DAEMON", "1"))).is_none());
        assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("OX_NO_DAEMON", "0"))).is_some());

        let standalone_ws = WorkspaceArgs {
            trust: true,
            ..WorkspaceArgs::default()
        };
        assert!(resolve(DaemonOverrideMode::Run, &standalone_ws, None).is_none());
    }

    #[test]
    fn resolve_daemon_client_target_enforces_explicit_flags_and_disabled_config_precedence() {
        let dir = TempDir::new().expect("tempdir");
        let sock = dir.path().join("d.sock");
        let base_flags = DaemonFlags {
            socket: Some(sock.clone()),
            ..DaemonFlags::default()
        };
        let force_flags = DaemonFlags {
            daemon: true,
            no_daemon: false,
            socket: Some(sock),
        };
        let ws = WorkspaceArgs::default();
        let standalone_ws = WorkspaceArgs {
            trust: true,
            ..WorkspaceArgs::default()
        };
        let storage = SessionStorageArgs::default();

        // Explicit `--daemon` overrides `OX_NO_DAEMON=1` and errors strictly on incompatible
        // overrides.
        let forced = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &force_flags,
                detach: false,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::AcpBridge,
            },
            None,
            |var| (var == "OX_NO_DAEMON").then(|| "1".to_owned()),
        )
        .expect("explicit --daemon overrides OX_NO_DAEMON");
        assert!(forced.is_some());

        assert!(
            resolve_daemon_client_target_with(
                DaemonClientTargetRequest {
                    flags: &force_flags,
                    detach: false,
                    workspace: &standalone_ws,
                    storage: &storage,
                    config_from_cli: false,
                    mode: DaemonOverrideMode::Run,
                },
                None,
                |_| None,
            )
            .is_err()
        );

        // Explicit `[daemon].enabled = false` stays standalone, while `--detach` still forces the
        // daemon unless `OX_NO_DAEMON` is set.
        let disabled_cfg = dir.path().join("disabled.toml");
        std::fs::write(
            &disabled_cfg,
            indoc! {"
                [daemon]
                enabled = false
            "},
        )
        .expect("write disabled cfg");
        let disabled_res = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: false,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            Some(disabled_cfg.clone()),
            |_| None,
        )
        .expect("disabled cfg resolves");
        assert!(disabled_res.is_none());

        let detach_forced = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: true,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            Some(disabled_cfg),
            |_| None,
        )
        .expect("--detach forces daemon");
        assert!(detach_forced.is_some());

        let detach_err = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: true,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            None,
            |var| (var == "OX_NO_DAEMON").then(|| "1".to_owned()),
        )
        .expect_err("--detach with OX_NO_DAEMON must error");
        assert!(detach_err.to_string().contains("OX_NO_DAEMON"));
    }

    #[test]
    fn resolve_daemon_client_target_enabled_mode_and_no_daemon_flag_precedence() {
        let dir = TempDir::new().expect("tempdir");
        let sock = dir.path().join("d.sock");
        let enabled_cfg = dir.path().join("enabled.toml");
        std::fs::write(
            &enabled_cfg,
            indoc! {"
                [daemon]
                enabled = true
            "},
        )
        .expect("write enabled cfg");
        let base_flags = DaemonFlags {
            socket: Some(sock.clone()),
            ..DaemonFlags::default()
        };
        let no_daemon_flags = DaemonFlags {
            no_daemon: true,
            socket: Some(sock),
            ..DaemonFlags::default()
        };
        let ws = WorkspaceArgs::default();
        let standalone_ws = WorkspaceArgs {
            trust: true,
            ..WorkspaceArgs::default()
        };
        let storage = SessionStorageArgs::default();

        // Explicit `[daemon].enabled = true` keeps daemon enabled in CI and ACP bridge mode, and
        // rejects incompatible overrides strictly.
        let ci_enabled = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: false,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            Some(enabled_cfg.clone()),
            |var| (var == "CI").then(|| "true".to_owned()),
        )
        .expect("enabled mode in CI resolves");
        assert!(ci_enabled.is_some());

        let acp_enabled = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: false,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::AcpBridge,
            },
            Some(enabled_cfg.clone()),
            |_| None,
        )
        .expect("enabled mode for ACP resolves");
        assert!(acp_enabled.is_some());

        assert!(
            resolve_daemon_client_target_with(
                DaemonClientTargetRequest {
                    flags: &base_flags,
                    detach: false,
                    workspace: &standalone_ws,
                    storage: &storage,
                    config_from_cli: false,
                    mode: DaemonOverrideMode::Run,
                },
                Some(enabled_cfg.clone()),
                |_| None,
            )
            .is_err()
        );

        // Explicit `--no-daemon` disables daemon under both Auto and Enabled.
        for cfg in [None, Some(enabled_cfg)] {
            let opted_out = resolve_daemon_client_target_with(
                DaemonClientTargetRequest {
                    flags: &no_daemon_flags,
                    detach: false,
                    workspace: &ws,
                    storage: &storage,
                    config_from_cli: false,
                    mode: DaemonOverrideMode::Run,
                },
                cfg,
                |_| None,
            )
            .expect("--no-daemon resolves");
            assert!(opted_out.is_none());
        }
    }

    #[test]
    fn resolve_daemon_client_target_reports_distinct_detach_errors_for_flag_and_env() {
        let dir = TempDir::new().expect("tempdir");
        let sock = dir.path().join("d.sock");
        let base_flags = DaemonFlags {
            socket: Some(sock.clone()),
            ..DaemonFlags::default()
        };
        let no_daemon_flags = DaemonFlags {
            no_daemon: true,
            socket: Some(sock),
            ..DaemonFlags::default()
        };
        let ws = WorkspaceArgs::default();
        let storage = SessionStorageArgs::default();

        let flag_err = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &no_daemon_flags,
                detach: true,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            None,
            |_| None,
        )
        .expect_err("--detach with --no-daemon must error");
        let flag_msg = flag_err.to_string();
        assert!(
            flag_msg.contains("--detach cannot be used with --no-daemon"),
            "{flag_msg}"
        );
        assert!(!flag_msg.contains("OX_NO_DAEMON"), "{flag_msg}");

        let env_err = resolve_daemon_client_target_with(
            DaemonClientTargetRequest {
                flags: &base_flags,
                detach: true,
                workspace: &ws,
                storage: &storage,
                config_from_cli: false,
                mode: DaemonOverrideMode::Run,
            },
            None,
            |var| (var == "OX_NO_DAEMON").then(|| "1".to_owned()),
        )
        .expect_err("--detach with OX_NO_DAEMON must error");
        let env_msg = env_err.to_string();
        assert!(env_msg.contains("OX_NO_DAEMON"), "{env_msg}");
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
        validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::Run)
            .expect("run mode allows cwd, model, and mode");

        let acp_err =
            validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::AcpBridge)
                .expect_err("acp bridge rejects cwd, model, and mode");
        let acp_msg = acp_err.to_string();
        assert!(acp_msg.contains("--cwd"));
        assert!(acp_msg.contains("--model"));
        assert!(acp_msg.contains("--mode"));

        // `--trust` is rejected in run, chat, and ACP bridge modes to avoid widening daemon trust.
        ws.trust = true;
        for mode in [
            DaemonOverrideMode::Run,
            DaemonOverrideMode::Chat,
            DaemonOverrideMode::AcpBridge,
        ] {
            let err = validate_daemon_client_overrides(&ws, &storage, false, mode)
                .expect_err("daemon client mode must reject --trust");
            let msg = err.to_string();
            assert!(msg.contains("--trust"), "{msg}");
            assert!(msg.contains("trusted.toml"), "{msg}");
            assert!(msg.contains("--no-daemon"), "{msg}");
        }
        ws.trust = false;

        // `OX_CONFIG` (`config_from_cli == false`) is allowed while CLI `--config`, `--session-db`,
        // and `--no-session` are daemon-startup-only flags.
        let mut cfg_ws = WorkspaceArgs::default();
        cfg_ws.provider.config = Some(PathBuf::from("/tmp/ox.toml"));
        for mode in [
            DaemonOverrideMode::Run,
            DaemonOverrideMode::Chat,
            DaemonOverrideMode::AcpBridge,
        ] {
            validate_daemon_client_overrides(&cfg_ws, &storage, false, mode)
                .expect("OX_CONFIG env var must be allowed in daemon client mode");
        }

        let custom_storage = SessionStorageArgs {
            no_session: true,
            session_db: Some(PathBuf::from("/tmp/sessions.db")),
        };
        for mode in [
            DaemonOverrideMode::Run,
            DaemonOverrideMode::Chat,
            DaemonOverrideMode::AcpBridge,
        ] {
            let err = validate_daemon_client_overrides(&cfg_ws, &custom_storage, true, mode)
                .expect_err("daemon client mode must reject startup-only overrides");
            let msg = err.to_string();
            assert!(msg.contains("--config"), "{msg}");
            assert!(msg.contains("--session-db"), "{msg}");
            assert!(msg.contains("--no-session"), "{msg}");
            assert!(msg.contains("ox daemon start"), "{msg}");
        }

        ws.provider.profile = Some("reviewer".to_owned());
        ws.max_turns = Some(5);
        let run_err =
            validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::Run)
                .expect_err("run mode rejects profile and max-turns");
        let run_msg = run_err.to_string();
        assert!(run_msg.contains("--profile"));
        assert!(run_msg.contains("--max-turns"));
    }

    #[tokio::test]
    async fn bridge_stdio_to_unix_exits_when_daemon_closes_while_stdin_stays_open() {
        const PAYLOAD: &str = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;

        let (client_stream, server_stream) = UnixStream::pair().expect("unix stream pair");
        let (_stdin_tx, stdin_rx) = tokio::io::duplex(64);
        let (mut stdout_rx, stdout_tx) = tokio::io::duplex(64);

        let server = tokio::spawn(async move {
            let mut writer = server_stream;
            writer
                .write_all(format!("{PAYLOAD}\n").as_bytes())
                .await
                .expect("write daemon line");
            writer.shutdown().await.expect("shutdown daemon write");
            drop(writer);
        });

        let bridge = bridge_stdio_to_unix(stdin_rx, stdout_tx, client_stream);
        tokio::time::timeout(Duration::from_secs(2), bridge)
            .await
            .expect("bridge should exit promptly when daemon closes")
            .expect("bridge ok");
        server.await.expect("server join");

        let mut reader = LineReader::new(&mut stdout_rx);
        let line = reader
            .read_line()
            .await
            .expect("read stdout")
            .expect("daemon line forwarded");
        assert_eq!(line, PAYLOAD);
    }

    #[tokio::test]
    async fn stop_daemon_with_timeout_errors_when_socket_remains_live() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("stuck.sock");
        let server = spawn_mock_stop_daemon(sock_path.clone(), std::process::id(), true, None);

        let mut out = Vec::new();
        let err = stop_daemon_with_timeout(&sock_path, false, Duration::from_millis(80), &mut out)
            .await
            .expect_err("stuck daemon must time out");
        assert!(err.to_string().contains("timed out waiting for ox daemon"));
        server.abort();
    }

    #[tokio::test]
    async fn stop_daemon_with_timeout_waits_for_pid_exit_after_socket_disconnect() {
        // 1. Passing case: socket closes immediately, then the stdin-gated child exits after the
        // disconnect signal.
        let dir = TempDir::new().expect("tempdir");
        let sock_pass = dir.path().join("pass.sock");
        let mut short_child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn short child");
        let short_stdin = short_child.stdin.take().expect("short child stdin");
        let short_pid = short_child.id().expect("short child pid");
        let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel();
        let reaper = tokio::spawn(async move {
            _ = disconnect_rx.await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(short_stdin);
            _ = short_child.wait().await;
        });

        let server =
            spawn_mock_stop_daemon(sock_pass.clone(), short_pid, false, Some(disconnect_tx));
        let mut out = Vec::new();
        stop_daemon_with_timeout(&sock_pass, false, Duration::from_secs(2), &mut out)
            .await
            .expect("stop should succeed once PID exits");
        assert!(
            !ox_sys::process::is_pid_alive(short_pid),
            "reported PID {short_pid} must be dead when stop_daemon_with_timeout returns"
        );
        _ = server.await;
        _ = reaper.await;

        // 2. Timeout case: socket closes immediately, but the reported PID outlives the timeout.
        let sock_timeout = dir.path().join("timeout.sock");
        let mut long_child = tokio::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn long child");
        let long_pid = long_child.id().expect("long child pid");

        let server = spawn_mock_stop_daemon(sock_timeout.clone(), long_pid, false, None);
        let mut out = Vec::new();
        let err =
            stop_daemon_with_timeout(&sock_timeout, false, Duration::from_millis(100), &mut out)
                .await
                .expect_err("stop must time out while PID remains alive");
        assert!(err.to_string().contains("timed out waiting for ox daemon"));
        _ = server.await;
        _ = long_child.start_kill();
        _ = long_child.wait().await;
    }

    fn spawn_mock_stop_daemon(
        sock_path: PathBuf,
        reported_pid: u32,
        keep_alive: bool,
        on_disconnect: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> tokio::task::JoinHandle<()> {
        let (listener, guard) = bind_private_unix_listener(&sock_path).expect("bind mock daemon");
        tokio::spawn(async move {
            let _socket_guard = guard;
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = LineReader::new(read_half);
                while let Ok(Some(line)) = reader.read_line().await {
                    if let Ok(req) = ox_jsonrpc::parse_request(&line)
                        && let Some(id) = req.id
                    {
                        let result = if req.method == "daemon/status" {
                            json!({
                                "pid": reported_pid,
                                "version": "0.0.0",
                                "socketPath": sock_path.display().to_string(),
                                "startedAt": "2026-01-01T00:00:00Z",
                                "uptimeSecs": 0,
                                "autoStarted": false,
                                "attachedClients": 1,
                                "liveSessions": 0,
                                "activeStandingHooks": 0,
                            })
                        } else {
                            json!({ "ok": true })
                        };
                        _ = write_message(&mut write_half, &Response::ok(id, result)).await;
                        if req.method == "daemon/shutdown" {
                            break;
                        }
                    }
                }
            }
            if keep_alive {
                while listener.accept().await.is_ok() {}
            } else {
                drop(listener);
                if let Some(tx) = on_disconnect {
                    _ = tx.send(());
                }
            }
        })
    }

    #[test]
    fn format_uptime_renders_human_readable_units() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(45), "45s");
        assert_eq!(format_uptime(60), "1m");
        assert_eq!(format_uptime(192), "3m 12s");
        assert_eq!(format_uptime(3_600), "1h");
        assert_eq!(format_uptime(8_100), "2h 15m");
        assert_eq!(format_uptime(86_400), "1d");
        assert_eq!(format_uptime(187_200), "2d 4h");
    }

    #[tokio::test]
    async fn resolve_attach_session_id_handles_explicit_zero_one_and_multiple_sessions() {
        async fn mock_daemon_with_sessions(
            sessions: serde_json::Value,
        ) -> (TempDir, DaemonClient, tokio::task::JoinHandle<()>) {
            let dir = TempDir::new().expect("tempdir");
            let sock_path = dir.path().join("attach-mock.sock");
            let (listener, guard) =
                bind_private_unix_listener(&sock_path).expect("bind mock daemon");
            let server = tokio::spawn(async move {
                let _socket_guard = guard;
                if let Ok((stream, _)) = listener.accept().await {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = LineReader::new(read_half);
                    while let Ok(Some(line)) = reader.read_line().await {
                        if let Ok(req) = ox_jsonrpc::parse_request(&line)
                            && let Some(id) = req.id
                        {
                            let reply = Response::ok(id, json!({ "sessions": sessions }));
                            _ = write_message(&mut write_half, &reply).await;
                        }
                    }
                }
            });
            let client = DaemonClient::connect(&sock_path)
                .await
                .expect("connect mock daemon");
            (dir, client, server)
        }

        // Explicit session ID returns immediately without querying the daemon.
        let (_dir, mut client, server) = mock_daemon_with_sessions(json!([])).await;
        let explicit = resolve_attach_session_id(&mut client, Some("explicit-id".into()))
            .await
            .expect("explicit session id");
        assert_eq!(explicit, "explicit-id");
        server.abort();

        // Zero live sessions fails with actionable guidance.
        let (_dir, mut client, server) = mock_daemon_with_sessions(json!([])).await;
        let empty_err = resolve_attach_session_id(&mut client, None)
            .await
            .expect_err("zero live sessions must fail");
        assert!(empty_err.to_string().contains("no live daemon sessions"));
        server.abort();

        // Single live session auto-selects its session ID.
        let one_session = json!([{
            "sessionId": "solo-session",
            "state": "idle",
            "cwd": "/tmp/work",
            "model": TEST_MODEL,
            "mode": "manual",
            "attachedClients": 0,
            "title": "Solo task",
            "latestSeq": 1
        }]);
        let (_dir, mut client, server) = mock_daemon_with_sessions(one_session).await;
        let selected = resolve_attach_session_id(&mut client, None)
            .await
            .expect("single live session auto-selects");
        assert_eq!(selected, "solo-session");
        server.abort();

        // Multiple live sessions fails and lists each candidate with instructions.
        let many_sessions = json!([
            {
                "sessionId": "session-1",
                "state": "idle",
                "cwd": "/tmp/alpha",
                "model": TEST_MODEL,
                "mode": "manual",
                "attachedClients": 0,
                "title": "First",
                "latestSeq": 2
            },
            {
                "sessionId": "session-2",
                "state": "running",
                "cwd": "/tmp/beta",
                "model": TEST_MODEL,
                "mode": "plan",
                "attachedClients": 1,
                "title": null,
                "latestSeq": 5
            }
        ]);
        let (_dir, mut client, server) = mock_daemon_with_sessions(many_sessions).await;
        let many_err = resolve_attach_session_id(&mut client, None)
            .await
            .expect_err("multiple live sessions must fail");
        let msg = many_err.to_string();
        assert!(msg.contains("ox attach <session-id>"), "{msg}");
        assert!(msg.contains("session-1 [idle] /tmp/alpha (First)"), "{msg}");
        assert!(
            msg.contains("session-2 [running] /tmp/beta ((untitled))"),
            "{msg}"
        );
        server.abort();
    }
}
