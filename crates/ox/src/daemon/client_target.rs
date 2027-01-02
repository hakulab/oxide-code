//! Daemon client target resolution, config-mismatch checks, and CLI flag override validation.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use ox_daemon::{DaemonMode, OX_NO_DAEMON_ENV, resolve_socket_path};
use ox_sys::env::{env_flag_enabled_from, is_ci_from};

use super::{canonicalize_or_keep, load_daemon_and_attachment_config_from, try_connect_daemon};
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
            "running ox daemon uses {daemon_desc}, which differs from OX_CONFIG \
             ({requested_display}) (restart with `ox daemon restart --config \
             {requested_display}` or pass --no-daemon to run standalone)"
        );
    }

    _ = writeln!(
        stderr,
        "warning: running ox daemon uses {daemon_desc}, which differs from OX_CONFIG ({requested_display}). Running standalone."
    );
    Ok(false)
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
