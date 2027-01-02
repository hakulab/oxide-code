//! Local session host daemon (`[daemon]`) diagnostics for `ox doctor`.

use std::env;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use ox_core::config::LoadedConfig;
use ox_daemon::{
    DaemonClient, DaemonConfig, DetachedPermissionPolicyConfig, OX_DAEMON_SOCKET_ENV,
    OX_NO_DAEMON_ENV, default_log_path_from, resolve_socket_path_from,
};
use ox_sys::env::{env_flag_enabled_from, is_ci_from};
use ox_sys::xdg;

use super::{CheckStatus, DiagnosticCheck, DoctorEnv};

const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_millis(200);

/// Validates `[daemon]` configuration and probes the local daemon socket without starting a
/// daemon.
pub(super) async fn check_daemon(
    loaded_config: Option<&LoadedConfig>,
    doctor_env: &DoctorEnv,
) -> DiagnosticCheck {
    let socket_env = doctor_env
        .lookup_env_vars
        .then(|| env::var_os(OX_DAEMON_SOCKET_ENV))
        .flatten();
    let runtime_dir = doctor_env.lookup_env_vars.then(xdg::runtime_dir).flatten();
    let state_home = doctor_env.lookup_env_vars.then(xdg::state_home).flatten();
    check_daemon_with(
        loaded_config,
        socket_env.as_deref(),
        runtime_dir.as_deref(),
        state_home.as_deref(),
        |var| doctor_env.env_var(var),
    )
    .await
}

pub(super) async fn check_daemon_with(
    loaded_config: Option<&LoadedConfig>,
    socket_env: Option<&OsStr>,
    runtime_dir: Option<&Path>,
    state_home: Option<&Path>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> DiagnosticCheck {
    let cfg = match loaded_config {
        Some(loaded) => match DaemonConfig::from_table(&loaded.config.daemon) {
            Ok(cfg) => cfg,
            Err(err) => {
                return DiagnosticCheck {
                    name: "daemon".to_owned(),
                    status: CheckStatus::Fail,
                    summary: "invalid [daemon] configuration".to_owned(),
                    details: vec![format!("{err:#}")],
                };
            }
        },
        None => DaemonConfig::default(),
    };

    let policy_label = match cfg.detached_permission_policy {
        DetachedPermissionPolicyConfig::Park => "park",
        DetachedPermissionPolicyConfig::Deny => "deny",
    };

    let mode = cfg.enabled;
    let idle_timeout_secs = cfg.idle_timeout_secs;
    let detached_timeout_secs = cfg.detached_permission_timeout_secs;
    let mut details = vec![
        format!("mode: {mode}"),
        format!("idle_timeout_secs: {idle_timeout_secs}"),
        format!("detached_permission_policy: {policy_label} (timeout: {detached_timeout_secs}s)"),
    ];

    if env_flag_enabled_from(OX_NO_DAEMON_ENV, &env_lookup) {
        details.push(format!("env: {OX_NO_DAEMON_ENV} is set (daemon disabled)"));
    }
    if is_ci_from(&env_lookup) {
        details.push("env: CI detected (auto mode stays standalone)".to_owned());
    }

    match default_log_path_from(state_home) {
        Some(path) => {
            let path_display = path.display();
            details.push(format!("stderr log: {path_display}"));
        }
        None => details.push("stderr log: unresolved (XDG_STATE_HOME / HOME unset)".to_owned()),
    }

    let socket_path = match resolve_socket_path_from(
        None,
        socket_env,
        cfg.socket_path.as_deref(),
        runtime_dir,
        state_home,
    ) {
        Ok(path) => path,
        Err(err) => {
            details.push(format!("socket: unresolved ({err})"));
            return DiagnosticCheck {
                name: "daemon".to_owned(),
                status: CheckStatus::Warn,
                summary: format!("daemon mode {mode} (socket path unresolved)"),
                details,
            };
        }
    };

    let socket_display = socket_path.display();
    details.push(format!("socket: {socket_display}"));

    let (status, state_label) = match probe_daemon_socket(&socket_path).await {
        SocketProbe::Listening => (CheckStatus::Pass, "running"),
        SocketProbe::Stopped => (CheckStatus::Pass, "stopped"),
        SocketProbe::StaleSocket => {
            details.push("note: stale socket file present (no listening daemon)".to_owned());
            (CheckStatus::Pass, "stopped")
        }
        SocketProbe::Error(err) => {
            details.push(format!("socket probe error: {err}"));
            (CheckStatus::Warn, "unreachable")
        }
    };
    details.push(format!("status: {state_label}"));

    DiagnosticCheck {
        name: "daemon".to_owned(),
        status,
        summary: format!("daemon mode {mode} ({state_label})"),
        details,
    }
}

enum SocketProbe {
    Listening,
    Stopped,
    StaleSocket,
    Error(String),
}

async fn probe_daemon_socket(socket_path: &Path) -> SocketProbe {
    match tokio::time::timeout(
        DAEMON_PROBE_TIMEOUT,
        DaemonClient::connect_stream(socket_path),
    )
    .await
    {
        Ok(Ok(_stream)) => SocketProbe::Listening,
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => SocketProbe::Stopped,
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => SocketProbe::StaleSocket,
        Ok(Err(err)) => SocketProbe::Error(err.to_string()),
        Err(_) => SocketProbe::Error("timed out probing daemon socket".to_owned()),
    }
}
