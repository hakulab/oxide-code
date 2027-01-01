//! Unix domain socket and log path resolution for `ox daemon`.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use ox_sys::xdg;
use sha2::{Digest as _, Sha256};

/// Environment variable overriding the daemon Unix domain socket path.
pub const OX_DAEMON_SOCKET_ENV: &str = "OX_DAEMON_SOCKET";

/// Environment variable disabling automatic daemon routing when set to a truthy value.
pub const OX_NO_DAEMON_ENV: &str = "OX_NO_DAEMON";

/// Conservative byte limit for Unix domain socket paths (macOS `sun_path` is 104 bytes including
/// NUL).
pub const MAX_SUN_PATH_BYTES: usize = 100;

const OX_DIR_NAME: &str = "ox";
const DAEMON_SOCKET_FILENAME: &str = "daemon.sock";
const DAEMON_LOG_FILENAME: &str = "daemon.log";

/// Resolves the daemon Unix domain socket path with precedence:
/// 1. Explicit CLI `--socket` override
/// 2. `OX_DAEMON_SOCKET` environment variable
/// 3. `[daemon].socket_path` configuration value
/// 4. `$XDG_RUNTIME_DIR/ox/daemon.sock` falling back to `$XDG_STATE_HOME/ox/daemon.sock`
///    (and a short hashed directory under `/tmp` if the XDG path exceeds [`MAX_SUN_PATH_BYTES`]).
pub fn resolve_socket_path(
    cli_override: Option<&Path>,
    config_override: Option<&Path>,
) -> Result<PathBuf> {
    let env_override = std::env::var_os(OX_DAEMON_SOCKET_ENV);
    resolve_socket_path_from(
        cli_override,
        env_override.as_deref(),
        config_override,
        xdg::runtime_dir().as_deref(),
        xdg::state_home().as_deref(),
    )
}

/// Deterministic helper resolving the daemon socket path from explicit inputs.
pub fn resolve_socket_path_from(
    cli_override: Option<&Path>,
    env_override: Option<&OsStr>,
    config_override: Option<&Path>,
    runtime_dir: Option<&Path>,
    state_home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = cli_override {
        return Ok(path.to_path_buf());
    }
    if let Some(env_path) = env_override.filter(|val| !val.is_empty()) {
        return Ok(PathBuf::from(env_path));
    }
    if let Some(path) = config_override {
        return Ok(path.to_path_buf());
    }

    let Some(base) = runtime_dir.or(state_home) else {
        bail!(
            "cannot resolve daemon socket path: XDG_RUNTIME_DIR, XDG_STATE_HOME, and HOME are unset"
        );
    };
    let direct = base.join(OX_DIR_NAME).join(DAEMON_SOCKET_FILENAME);
    if direct.as_os_str().as_encoded_bytes().len() <= MAX_SUN_PATH_BYTES {
        return Ok(direct);
    }

    let uid = rustix::process::geteuid().as_raw();
    let digest = Sha256::digest(direct.as_os_str().as_encoded_bytes());
    let mut short_hex = String::with_capacity(16);
    for byte in &digest[..8] {
        _ = write!(short_hex, "{byte:02x}");
    }
    Ok(PathBuf::from("/tmp")
        .join(format!("ox-{uid}-{short_hex}"))
        .join("d.sock"))
}

/// Returns the default stderr log file path (`$XDG_STATE_HOME/ox/daemon.log`) for background and
/// auto-started daemons.
///
/// Captures detached stderr output (panics and early startup errors) and remains 0 bytes on clean
/// runs unless `OX_LOG_STDERR=1` is set. Structured daemon lifecycle logs go to
/// `$XDG_STATE_HOME/ox/logs/ox.log`.
#[must_use]
pub fn default_log_path() -> Option<PathBuf> {
    default_log_path_from(xdg::state_home().as_deref())
}

/// Deterministic counterpart to [`default_log_path`] using an explicit `XDG_STATE_HOME` path.
#[must_use]
pub fn default_log_path_from(state_home: Option<&Path>) -> Option<PathBuf> {
    state_home.map(|dir| dir.join(OX_DIR_NAME).join(DAEMON_LOG_FILENAME))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    use super::{MAX_SUN_PATH_BYTES, resolve_socket_path_from};

    #[test]
    fn socket_path_precedence_and_xdg_fallback() {
        let cli = Path::new("/tmp/cli.sock");
        let env = OsStr::new("/tmp/env.sock");
        let cfg = Path::new("/tmp/cfg.sock");
        let rt = Path::new("/run/user/1000");
        let st = Path::new("/home/u/.local/state");

        assert_eq!(
            resolve_socket_path_from(Some(cli), Some(env), Some(cfg), Some(rt), Some(st))
                .expect("cli wins"),
            PathBuf::from("/tmp/cli.sock")
        );
        assert_eq!(
            resolve_socket_path_from(None, Some(env), Some(cfg), Some(rt), Some(st))
                .expect("env wins"),
            PathBuf::from("/tmp/env.sock")
        );
        assert_eq!(
            resolve_socket_path_from(None, Some(OsStr::new("")), Some(cfg), Some(rt), Some(st))
                .expect("cfg wins over empty env"),
            PathBuf::from("/tmp/cfg.sock")
        );
        assert_eq!(
            resolve_socket_path_from(None, None, None, Some(rt), Some(st))
                .expect("runtime dir wins"),
            PathBuf::from("/run/user/1000/ox/daemon.sock")
        );
        assert_eq!(
            resolve_socket_path_from(None, None, None, None, Some(st))
                .expect("state home fallback"),
            PathBuf::from("/home/u/.local/state/ox/daemon.sock")
        );
        assert!(resolve_socket_path_from(None, None, None, None, None).is_err());
    }

    #[test]
    fn overlong_xdg_socket_path_falls_back_to_short_hashed_path() {
        let long_base = PathBuf::from("/".to_owned() + &"a".repeat(120));
        let resolved = resolve_socket_path_from(None, None, None, Some(&long_base), None)
            .expect("hashed fallback");
        assert!(
            resolved.as_os_str().as_encoded_bytes().len() <= MAX_SUN_PATH_BYTES,
            "path too long: {}",
            resolved.display()
        );
        let expected_prefix = format!("/tmp/ox-{}-", rustix::process::geteuid().as_raw());
        assert!(
            resolved.to_string_lossy().starts_with(&expected_prefix),
            "unexpected path: {}",
            resolved.display()
        );
    }
}
