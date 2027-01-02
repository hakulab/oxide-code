//! Daemon client target resolution, daemon mismatch checks, and CLI flag override validation.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use ox_daemon::{
    DaemonClient, DaemonMode, DaemonStatusResult, OX_NO_DAEMON_ENV, resolve_socket_path,
};
use ox_sys::env::{env_flag_enabled_from, is_ci_from};
use ox_sys::fs::current_exe_canonical;

use super::{
    DAEMON_STOP_WAIT, canonicalize_or_keep, load_daemon_and_attachment_config_from,
    try_connect_daemon,
};
use crate::runtime::resolve_default_config_path;
use crate::{DaemonFlags, SessionStorageArgs, WorkspaceArgs};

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

    let requested_config = (!req.config_from_cli)
        .then_some(req.workspace.provider.config.as_deref())
        .flatten();
    let client_exe = current_exe_canonical();
    if !resolve_daemon_mismatch(
        &target.socket_path,
        requested_config,
        env!("CARGO_PKG_VERSION"),
        client_exe.as_deref(),
        target.strict,
        DAEMON_STOP_WAIT,
        &mut std::io::stderr(),
    )
    .await?
    {
        return Ok(None);
    }

    Ok(Some(target))
}

pub(super) fn resolve_daemon_client_target_with(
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

pub(super) async fn resolve_daemon_mismatch(
    socket_path: &Path,
    requested_config: Option<&Path>,
    client_version: &str,
    client_exe: Option<&Path>,
    strict: bool,
    stop_timeout: Duration,
    stderr: &mut impl Write,
) -> Result<bool> {
    let Some(mut client) = try_connect_daemon(socket_path).await? else {
        return Ok(true);
    };

    let status = match client.status().await {
        Ok(status) => status,
        Err(err) => {
            drop(client);
            if try_connect_daemon(socket_path).await?.is_none() {
                return Ok(true);
            }
            return Err(err);
        }
    };

    let Some(mismatch) =
        detect_daemon_mismatch(&status, requested_config, client_version, client_exe)
    else {
        _ = client.close_connection().await;
        return Ok(true);
    };

    let mut live_sessions = status.live_sessions;
    let restart_cmd = mismatch.restart_hint();

    if mismatch.can_auto_restart(live_sessions) {
        let desc = mismatch.description(live_sessions);
        let deadline = tokio::time::Instant::now() + stop_timeout;
        let stop_outcome = match tokio::time::timeout_at(deadline, client.shutdown_if_idle()).await
        {
            Ok(Ok(res)) if !res.ok => {
                _ = client.close_connection().await;
                live_sessions = res.live_sessions.max(1);
                None
            }
            Ok(Ok(_)) => {
                drop(client);
                Some(wait_for_daemon_pid_exit(socket_path, status.pid, deadline).await)
            }
            Ok(Err(err)) => {
                drop(client);
                if wait_for_daemon_pid_exit(socket_path, status.pid, deadline)
                    .await
                    .is_ok()
                {
                    Some(Ok(()))
                } else {
                    Some(Err(err))
                }
            }
            Err(_) => {
                drop(client);
                let pid = status.pid;
                let socket_display = socket_path.display();
                Some(Err(anyhow!(
                    "timed out waiting for ox daemon (pid {pid}) at {socket_display} to stop"
                )))
            }
        };

        if let Some(outcome) = stop_outcome {
            match outcome {
                Ok(()) => {
                    _ = writeln!(stderr, "restarting idle ox daemon ({desc}).");
                    return Ok(true);
                }
                Err(err) => {
                    if strict {
                        bail!(
                            "{desc}, and automatic restart failed: {err:#} \
                             (restart with `{restart_cmd}` or pass --no-daemon to run standalone)"
                        );
                    }
                    _ = writeln!(
                        stderr,
                        "warning: {desc}, and automatic restart failed: {err:#}. Running standalone."
                    );
                    return Ok(false);
                }
            }
        }
    } else {
        _ = client.close_connection().await;
    }

    let desc = mismatch.description(live_sessions);
    if strict {
        bail!("{desc} (restart with `{restart_cmd}` or pass --no-daemon to run standalone)");
    }

    if matches!(mismatch, DaemonMismatch::Config { .. }) {
        _ = writeln!(stderr, "warning: {desc}. Running standalone.");
    } else {
        _ = writeln!(
            stderr,
            "warning: {desc} (run `{restart_cmd}` when ready). Running standalone."
        );
    }
    Ok(false)
}

pub(super) fn detect_daemon_mismatch(
    status: &DaemonStatusResult,
    requested_config: Option<&Path>,
    client_version: &str,
    client_exe: Option<&Path>,
) -> Option<DaemonMismatch> {
    if let Some(requested_config) = requested_config {
        let requested = canonicalize_or_keep(requested_config);
        let daemon_config = status
            .config_path
            .as_deref()
            .map(|path| canonicalize_or_keep(Path::new(path)));
        if daemon_config.as_deref() != Some(requested.as_path()) {
            return Some(DaemonMismatch::Config {
                daemon_config,
                requested_config: requested,
            });
        }
    }

    if status.version != client_version {
        return Some(DaemonMismatch::Version {
            daemon_version: status.version.clone(),
            client_version: client_version.to_owned(),
        });
    }

    if let (Some(daemon_exe), Some(client_exe)) = (status.exe_path.as_deref(), client_exe) {
        let daemon_exe = canonicalize_or_keep(Path::new(daemon_exe));
        let client_exe = canonicalize_or_keep(client_exe);
        if daemon_exe != client_exe {
            return Some(DaemonMismatch::Executable {
                daemon_exe,
                client_exe,
            });
        }
    }

    None
}

async fn wait_for_daemon_pid_exit(
    socket_path: &Path,
    target_pid: u32,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let check_pid = (target_pid != std::process::id()).then_some(target_pid);
    while tokio::time::Instant::now() < deadline {
        if let Some(pid) = check_pid
            && ox_sys::process::is_pid_alive(pid)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        match DaemonClient::connect(socket_path).await {
            Err(_) => return Ok(()),
            Ok(mut probe) => match tokio::time::timeout_at(deadline, probe.status()).await {
                Ok(Ok(status)) => {
                    _ = tokio::time::timeout_at(deadline, probe.close_connection()).await;
                    if status.pid != target_pid {
                        return Ok(());
                    }
                }
                Ok(Err(_)) => {}
                Err(_) => break,
            },
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let socket_display = socket_path.display();
    bail!("timed out waiting for ox daemon (pid {target_pid}) at {socket_display} to stop");
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DaemonMismatch {
    Config {
        daemon_config: Option<PathBuf>,
        requested_config: PathBuf,
    },
    Version {
        daemon_version: String,
        client_version: String,
    },
    Executable {
        daemon_exe: PathBuf,
        client_exe: PathBuf,
    },
}

impl DaemonMismatch {
    fn can_auto_restart(&self, live_sessions: usize) -> bool {
        match self {
            Self::Config { .. } => false,
            Self::Version { .. } | Self::Executable { .. } => live_sessions == 0,
        }
    }

    fn description(&self, live_sessions: usize) -> String {
        match self {
            Self::Config {
                daemon_config,
                requested_config,
            } => {
                let requested_display = requested_config.display();
                let daemon_desc = daemon_config
                    .as_ref()
                    .map_or_else(|| "no config file".to_owned(), |p| p.display().to_string());
                format!(
                    "running ox daemon uses {daemon_desc}, which differs from OX_CONFIG \
                     ({requested_display})"
                )
            }
            Self::Version {
                daemon_version,
                client_version,
            } => {
                let daemon_ver = if daemon_version.is_empty() {
                    "unknown".to_owned()
                } else {
                    format!("v{daemon_version}")
                };
                let sessions_note = active_sessions_suffix(live_sessions);
                format!(
                    "running ox daemon is {daemon_ver}{sessions_note}, which differs from current \
                     ox v{client_version}"
                )
            }
            Self::Executable {
                daemon_exe,
                client_exe,
            } => {
                let daemon_display = daemon_exe.display();
                let client_display = client_exe.display();
                let sessions_note = active_sessions_suffix(live_sessions);
                format!(
                    "running ox daemon uses {daemon_display}{sessions_note}, which differs from \
                     current binary {client_display}"
                )
            }
        }
    }

    fn restart_hint(&self) -> String {
        match self {
            Self::Config {
                requested_config, ..
            } => {
                let path = requested_config.display();
                format!("ox daemon restart --config {path}")
            }
            Self::Version { .. } | Self::Executable { .. } => "ox daemon restart".to_owned(),
        }
    }
}

fn active_sessions_suffix(live_sessions: usize) -> String {
    match live_sessions {
        0 => String::new(),
        1 => " (1 active session)".to_owned(),
        n => format!(" ({n} active sessions)"),
    }
}

enum DaemonOverrideConflict {
    Trust,
    StartupOnly(Vec<&'static str>),
    Unsupported(Vec<&'static str>),
}

pub(super) fn validate_daemon_client_overrides(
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
            "--trust cannot be passed {context} because it would widen trust across the shared \
             daemon (add the directory to $XDG_STATE_HOME/ox/trusted.toml, start the daemon \
             explicitly with `ox daemon start --trust`, or pass --no-daemon to run standalone)"
        ),
        DaemonOverrideConflict::StartupOnly(flags) => {
            let flags = flags.join(", ");
            bail!(
                "{flags} cannot be overridden {context} (configure them on `ox daemon start` / \
                 `ox daemon restart`, or pass --no-daemon to run standalone)"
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
    if workspace.provider.no_profile {
        unsupported.push("--no-profile");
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
