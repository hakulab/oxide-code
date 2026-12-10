//! Unix domain socket lifecycle and access-control helpers for local NDJSON-RPC daemons.

use std::fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio::net::{UnixListener, UnixStream};

use crate::{Response, RpcError};

/// Standard error message returned when a Unix-socket client attempts `shutdown`.
pub const SHUTDOWN_OVER_SOCKET_MESSAGE: &str = "shutdown is not permitted over Unix socket";

/// Removes a Unix domain socket file when dropped while holding its companion `.lock` file.
#[derive(Debug)]
pub struct SocketGuard {
    socket_path: PathBuf,
    _lock_file: File,
}

impl SocketGuard {
    /// Returns the path of the guarded Unix domain socket file.
    pub fn path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Builds a JSON-RPC `-32600` error response rejecting `shutdown` over a shared Unix socket.
pub fn reject_socket_shutdown(id: Value) -> Response {
    Response::err(id, RpcError::invalid_request(SHUTDOWN_OVER_SOCKET_MESSAGE))
}

/// Returns the companion lock file path (`<socket_path>.lock`) for a Unix domain socket.
pub fn lock_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Binds a private (`0o600`) Unix domain socket listener at `path`, creating missing parent
/// directories with `0o700` permissions and cleaning up stale socket files under an exclusive
/// companion `.lock` file.
///
/// Returns `io::ErrorKind::AddrInUse` if another live listener holds the companion lock, and
/// `io::ErrorKind::AlreadyExists` if `path` is a non-socket file.
pub fn bind_private_unix_listener(path: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }

    let lock_path = lock_path_for(path);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;

    match lock_file.try_lock() {
        Ok(()) => {}

        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("Unix socket is already in use: {}", path.display()),
            ));
        }

        Err(TryLockError::Error(err)) => return Err(err),
    }

    lock_file.set_permissions(Permissions::from_mode(0o600))?;

    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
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
    let guard = SocketGuard {
        socket_path: path.to_path_buf(),
        _lock_file: lock_file,
    };
    std::fs::set_permissions(guard.path(), Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

/// Verifies that the peer connected to `stream` belongs to the current effective user ID.
///
/// Returns `io::ErrorKind::PermissionDenied` when the peer's UID does not match.
pub fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
    verify_peer_uid_expected(stream, rustix::process::geteuid().as_raw())
}

/// Verifies that the peer connected to `stream` has the expected Unix user ID.
///
/// Returns `io::ErrorKind::PermissionDenied` when the peer's UID does not match `expected_uid`.
fn verify_peer_uid_expected(stream: &UnixStream, expected_uid: u32) -> io::Result<()> {
    let cred = stream.peer_cred()?;
    let peer_uid = cred.uid();
    if peer_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer UID {peer_uid} does not match expected UID {expected_uid}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};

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

    #[test]
    fn lock_path_for_appends_lock_suffix_without_replacing_extension() {
        assert_eq!(
            lock_path_for(Path::new("/tmp/daemon.sock")),
            PathBuf::from("/tmp/daemon.sock.lock")
        );
        assert_eq!(
            lock_path_for(Path::new("/tmp/daemon")),
            PathBuf::from("/tmp/daemon.lock")
        );
    }

    #[tokio::test]
    async fn bind_private_unix_listener_sets_permissions_and_guard_cleans_up() {
        let dir = tempdir().expect("tempdir");
        let sock_dir = dir.path().join("private");
        let sock_path = sock_dir.join("daemon.sock");
        let lock_path = lock_path_for(&sock_path);

        let (listener, guard) =
            bind_private_unix_listener(&sock_path).expect("bind private listener");
        assert_eq!(guard.path(), sock_path.as_path());
        assert_mode(&sock_dir, 0o700);
        assert_mode(&sock_path, 0o600);
        assert_mode(&lock_path, 0o600);

        let live_err =
            bind_private_unix_listener(&sock_path).expect_err("binding over live socket must fail");
        assert_eq!(live_err.kind(), ErrorKind::AddrInUse);

        drop(listener);
        drop(guard);
        assert!(!sock_path.exists());
        assert!(lock_path.exists());
    }

    #[tokio::test]
    async fn bind_private_unix_listener_replaces_stale_socket_with_and_without_lock() {
        let dir = tempdir().expect("tempdir");

        // Stale socket without a companion `.lock` file.
        let stale_no_lock = dir.path().join("stale-no-lock.sock");
        let stale_listener = UnixListener::bind(&stale_no_lock).expect("bind stale socket");
        drop(stale_listener);
        assert!(stale_no_lock.exists());
        assert!(!lock_path_for(&stale_no_lock).exists());

        let (listener, guard) =
            bind_private_unix_listener(&stale_no_lock).expect("stale socket should be replaced");
        assert_mode(&lock_path_for(&stale_no_lock), 0o600);
        UnixStream::connect(&stale_no_lock)
            .await
            .expect("connect to replaced socket");
        drop(listener);
        drop(guard);

        // Stale socket with an unlocked, overly permissive companion `.lock` file left behind.
        let stale_with_lock = dir.path().join("stale-with-lock.sock");
        let stale_listener = UnixListener::bind(&stale_with_lock).expect("bind stale socket");
        drop(stale_listener);
        let lock_path = lock_path_for(&stale_with_lock);
        let stale_lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&lock_path)
            .expect("create stale lock file");
        stale_lock_file
            .set_permissions(Permissions::from_mode(0o644))
            .expect("set permissive lock mode");
        drop(stale_lock_file);
        assert!(stale_with_lock.exists());
        assert!(lock_path.exists());
        assert_mode(&lock_path, 0o644);

        let (listener, guard) = bind_private_unix_listener(&stale_with_lock)
            .expect("stale socket with unlocked .lock should be replaced");
        assert_mode(&lock_path, 0o600);
        UnixStream::connect(&stale_with_lock)
            .await
            .expect("connect to replaced socket");
        drop(listener);
        drop(guard);
    }

    #[tokio::test]
    async fn bind_private_unix_listener_rejects_non_socket_file() {
        let dir = tempdir().expect("tempdir");
        let regular_file = dir.path().join("not-a-socket");
        std::fs::write(&regular_file, "hello").expect("write regular file");

        let err = bind_private_unix_listener(&regular_file)
            .expect_err("regular file must not be removed");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&regular_file).expect("read regular file"),
            "hello"
        );

        let target_sock = dir.path().join("target.sock");
        let target_listener = UnixListener::bind(&target_sock).expect("bind target socket");
        drop(target_listener);
        let link_path = dir.path().join("link.sock");
        symlink(&target_sock, &link_path).expect("create symlink to socket");

        let link_err = bind_private_unix_listener(&link_path)
            .expect_err("symlink to socket must not be unlinked");
        assert_eq!(link_err.kind(), ErrorKind::AlreadyExists);
        assert!(
            std::fs::symlink_metadata(&link_path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test]
    async fn bind_private_unix_listener_concurrent_race_elects_single_winner() {
        const CONTENDERS: usize = 8;

        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("race.sock");
        let barrier = Arc::new(Barrier::new(CONTENDERS));
        let handle = tokio::runtime::Handle::current();

        let threads: Vec<_> = (0..CONTENDERS)
            .map(|_| {
                let path = sock_path.clone();
                let barrier = Arc::clone(&barrier);
                let handle = handle.clone();
                std::thread::spawn(move || {
                    let _enter = handle.enter();
                    barrier.wait();
                    bind_private_unix_listener(&path)
                })
            })
            .collect();

        let mut winners = Vec::new();
        let mut addr_in_use = 0usize;
        for thread in threads {
            match thread.join().expect("join contender thread") {
                Ok(bound) => winners.push(bound),
                Err(err) => {
                    assert_eq!(err.kind(), ErrorKind::AddrInUse);
                    addr_in_use += 1;
                }
            }
        }

        assert_eq!(winners.len(), 1, "exactly one contender must win the lock");
        assert_eq!(addr_in_use, CONTENDERS - 1);

        // Winner's listener must still be intact and accepting connections.
        let (listener, guard) = winners.pop().expect("winner");
        let connect_fut = UnixStream::connect(&sock_path);
        let accept_fut = listener.accept();
        let (client, accepted) = tokio::join!(connect_fut, accept_fut);
        client.expect("client connects to winner");
        accepted.expect("winner accepts client");
        drop(listener);
        drop(guard);
    }

    #[tokio::test]
    async fn verify_peer_uid_accepts_current_uid_and_rejects_mismatch() {
        let (client, server) = UnixStream::pair().expect("unix stream pair");
        verify_peer_uid(&client).expect("current uid matches on client");
        verify_peer_uid(&server).expect("current uid matches on server");

        let wrong_uid = rustix::process::geteuid().as_raw().wrapping_add(1);
        let err = verify_peer_uid_expected(&server, wrong_uid)
            .expect_err("mismatched uid must be rejected");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }

    fn assert_mode(path: &Path, expected: u32) {
        let actual = std::fs::metadata(path)
            .expect("path metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            actual,
            expected,
            "unexpected permissions on {}",
            path.display()
        );
    }
}
