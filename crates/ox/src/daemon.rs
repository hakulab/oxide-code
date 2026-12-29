//! `ox daemon`, `ox attach`, `ox run --daemon`, and `ox acp --daemon` CLI handlers and runtime
//! wiring.

mod client_target;
mod headless;
mod server;

use std::io::{ErrorKind, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonConfig, resolve_socket_path, spawn_detached_daemon,
    wait_for_daemon_connect,
};
use ox_sys::fs::collapse_tilde;
use serde_json::json;

pub(crate) use self::client_target::{
    DaemonClientTargetRequest, DaemonOverrideMode, resolve_daemon_client_target,
};
use self::headless::handle_daemon_stream_frame;
pub(crate) use self::headless::{run_acp_daemon_bridge, run_headless_via_daemon};
use self::server::run_daemon_foreground;
use crate::runtime::{
    resolve_config_source, resolve_default_config_path, resolve_workdir, wait_for_shutdown_signal,
};

const DAEMON_START_WAIT: Duration = Duration::from_secs(10);
const DAEMON_STOP_WAIT: Duration = Duration::from_secs(5);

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
                "multiple live daemon sessions found (specify one with `ox attach <session-id>`):"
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

fn load_daemon_config(explicit_config: Option<&Path>) -> Result<DaemonConfig> {
    Ok(load_daemon_and_attachment_config(explicit_config)?.0)
}

fn load_daemon_and_attachment_config(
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

#[cfg(test)]
mod tests;
