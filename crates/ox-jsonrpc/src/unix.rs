//! Unix domain socket lifecycle and access-control helpers for local NDJSON-RPC daemons.

use std::io;
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::net::{UnixListener, UnixStream};

use crate::{Response, RpcError};

/// Standard error message returned when a Unix-socket client attempts `shutdown`.
pub const SHUTDOWN_OVER_SOCKET_MESSAGE: &str = "shutdown is not permitted over Unix socket";

const SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Removes a Unix domain socket file when dropped.
#[derive(Debug)]
pub struct SocketGuard(PathBuf);

impl SocketGuard {
    /// Returns the path of the guarded Unix domain socket file.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

/// Builds a JSON-RPC `-32600` error response rejecting `shutdown` over a shared Unix socket.
pub fn reject_socket_shutdown(id: Value) -> Response {
    Response::err(id, RpcError::invalid_request(SHUTDOWN_OVER_SOCKET_MESSAGE))
}

/// Returns `true` when a live listener is currently accepting connections on the Unix socket at
/// `path`.
pub async fn is_socket_live(path: &Path) -> bool {
    tokio::time::timeout(SOCKET_PROBE_TIMEOUT, UnixStream::connect(path))
        .await
        .is_ok_and(|res| res.is_ok())
}

/// Binds a private (`0o600`) Unix domain socket listener at `path`, creating missing parent
/// directories with `0o700` permissions and cleaning up stale socket files.
///
/// Returns `io::ErrorKind::AlreadyExists` if `path` is a live Unix socket or a non-socket file.
pub async fn bind_private_unix_listener(path: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if is_socket_live(path).await {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Unix socket is already in use: {}", path.display()),
                ));
            }
            std::fs::remove_file(path)?;
        }

        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to remove non-socket path {}", path.display()),
            ));
        }

        Err(err) if err.kind() == io::ErrorKind::NotFound => {}

        Err(err) => return Err(err),
    }

    let listener = UnixListener::bind(path)?;
    let guard = SocketGuard(path.to_path_buf());
    std::fs::set_permissions(guard.path(), std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::INVALID_REQUEST;

    #[test]
    fn reject_socket_shutdown_returns_invalid_request_error() {
        let resp = reject_socket_shutdown(json!(7));
        assert_eq!(resp.id, json!(7));
        assert_eq!(resp.result, None);
        let err = resp.error.expect("error payload");
        assert_eq!(err.code, INVALID_REQUEST);
        assert_eq!(err.message, SHUTDOWN_OVER_SOCKET_MESSAGE);
    }

    #[tokio::test]
    async fn bind_private_unix_listener_sets_permissions_and_guard_cleans_up() {
        let dir = tempdir().expect("tempdir");
        let sock_dir = dir.path().join("private");
        let sock_path = sock_dir.join("daemon.sock");

        let (listener, guard) = bind_private_unix_listener(&sock_path)
            .await
            .expect("bind private listener");
        assert_eq!(guard.path(), sock_path.as_path());

        let dir_mode = std::fs::metadata(&sock_dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let sock_mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);
        assert!(is_socket_live(&sock_path).await);

        let live_err = bind_private_unix_listener(&sock_path)
            .await
            .expect_err("binding over live socket must fail");
        assert_eq!(live_err.kind(), ErrorKind::AlreadyExists);

        drop(listener);
        drop(guard);
        assert!(!sock_path.exists());
        assert!(!is_socket_live(&sock_path).await);
    }

    #[tokio::test]
    async fn bind_private_unix_listener_replaces_stale_socket_and_rejects_regular_file() {
        let dir = tempdir().expect("tempdir");

        let stale_path = dir.path().join("stale.sock");
        let stale_listener = UnixListener::bind(&stale_path).expect("bind stale socket");
        drop(stale_listener);
        assert!(stale_path.exists());
        assert!(!is_socket_live(&stale_path).await);

        let (_listener, guard) = bind_private_unix_listener(&stale_path)
            .await
            .expect("stale socket should be replaced");
        assert!(is_socket_live(&stale_path).await);
        drop(guard);

        let regular_file = dir.path().join("not-a-socket");
        std::fs::write(&regular_file, "hello").expect("write regular file");
        let err = bind_private_unix_listener(&regular_file)
            .await
            .expect_err("regular file must not be removed");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert!(regular_file.exists());
    }
}
