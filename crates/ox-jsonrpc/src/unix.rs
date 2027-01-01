//! Unix domain socket lifecycle and access-control helpers for local NDJSON-RPC daemons.

use std::fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::future::Future;
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rustix::fs::OFlags;
use rustix::io::Errno;
use serde_json::Value;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{Response, RpcError};

const TRANSIENT_ACCEPT_BACKOFF: Duration = Duration::from_millis(10);

/// Standard error message returned when a Unix-socket client attempts `shutdown`.
pub const SHUTDOWN_OVER_SOCKET_MESSAGE: &str = "shutdown is not permitted over Unix socket";

#[derive(Debug)]
struct LockGuard(File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Unlock before close: concurrent `posix_spawn` briefly refs the open file description.
        _ = self.0.unlock();
    }
}

/// Removes a Unix domain socket file when dropped while holding its companion `.lock` file.
#[derive(Debug)]
pub struct SocketGuard {
    socket_path: PathBuf,
    unlinked: bool,
    // Held until `Drop` so the companion `.lock` file stays exclusively locked for the socket's
    // lifetime.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "held for its Drop impl to keep the companion lock file locked"
        )
    )]
    lock_file: LockGuard,
}

impl SocketGuard {
    /// Returns the path of the guarded Unix domain socket file.
    pub fn path(&self) -> &Path {
        &self.socket_path
    }

    /// Unlinks the socket file while retaining the exclusive companion `.lock` file.
    ///
    /// Calling this before shutdown cleanup ensures new `connect(2)` calls fail at the VFS layer
    /// (`io::ErrorKind::NotFound`) even if a concurrent `posix_spawn` briefly holds a reference to
    /// the listener's open file description, while preventing another listener from binding the
    /// same path until the guard is dropped.
    pub fn unlink_socket(&mut self) {
        if !self.unlinked {
            _ = std::fs::remove_file(&self.socket_path);
            self.unlinked = true;
        }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.unlink_socket();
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
    if let Some(parent) = socket_parent_dir(path) {
        if parent != Path::new(".") {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        verify_private_parent_dir(parent)?;
    }

    let lock_path = lock_path_for(path);
    let lock_file = loop {
        let candidate = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
            .open(&lock_path)?;

        match candidate.try_lock() {
            Ok(()) => {}

            Err(TryLockError::WouldBlock) => {
                if lock_path_matches_fd(&lock_path, &candidate)? {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("Unix socket is already in use: {}", path.display()),
                    ));
                }
                continue;
            }

            Err(TryLockError::Error(err)) => return Err(err),
        }

        let candidate = LockGuard(candidate);
        if lock_path_matches_fd(&lock_path, &candidate.0)? {
            break candidate;
        }
    };
    lock_file.0.set_permissions(Permissions::from_mode(0o600))?;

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
        unlinked: false,
        lock_file,
    };
    std::fs::set_permissions(guard.path(), Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

fn lock_path_matches_fd(lock_path: &Path, file: &File) -> io::Result<bool> {
    let fd_meta = file.metadata()?;
    match std::fs::symlink_metadata(lock_path) {
        Ok(path_meta) => Ok(path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn socket_parent_dir(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

fn verify_private_parent_dir(parent: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to bind private Unix socket inside non-directory or symlink {}",
                parent.display()
            ),
        ));
    }
    let expected_uid = rustix::process::geteuid().as_raw();
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to bind private Unix socket inside directory {} owned by UID {} (expected {expected_uid})",
                parent.display(),
                meta.uid()
            ),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;
        let updated = std::fs::symlink_metadata(parent)?;
        if updated.file_type().is_symlink()
            || !updated.file_type().is_dir()
            || updated.uid() != expected_uid
            || updated.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to bind private Unix socket inside group or world accessible directory {} (mode {:o})",
                    parent.display(),
                    updated.mode() & 0o7777
                ),
            ));
        }
    }
    Ok(())
}

/// Connects to the Unix domain socket at `path` and verifies that the peer belongs to the current
/// effective user ID via [`verify_peer_uid`].
///
/// Returns `io::ErrorKind::PermissionDenied` when the peer's UID does not match.
pub async fn connect_verified(path: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path).await?;
    verify_peer_uid(&stream)?;
    Ok(stream)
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

/// Serves incoming Unix domain socket connections on `listener` until `shutdown` is cancelled or
/// `idle_timeout` elapses with zero active connections. Shutdown takes priority over a ready
/// connection, which in turn takes priority over an expired idle timeout.
///
/// Verifies every accepted peer with [`verify_peer_uid`] before spawning `on_connection` onto an
/// internal [`JoinSet`]. Transient accept errors are retried after a brief backoff instead of
/// terminating the loop. When the accept loop exits (on `shutdown`, `idle_timeout`, or a
/// non-transient accept error), [`JoinSet::shutdown`] aborts all active connection tasks and awaits
/// their termination before returning.
pub async fn serve_unix_socket<F, Fut>(
    listener: UnixListener,
    idle_timeout: Option<Duration>,
    shutdown: Option<CancellationToken>,
    on_connection: F,
) -> io::Result<()>
where
    F: FnMut(UnixStream) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    serve_connections(
        || async { listener.accept().await.map(|(stream, _)| stream) },
        idle_timeout,
        shutdown,
        on_connection,
    )
    .await
}

async fn serve_connections<A, F, Fut>(
    mut accept: impl FnMut() -> A,
    idle_timeout: Option<Duration>,
    shutdown: Option<CancellationToken>,
    mut on_connection: F,
) -> io::Result<()>
where
    A: Future<Output = io::Result<UnixStream>>,
    F: FnMut(UnixStream) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let active_clients = Arc::new(AtomicUsize::new(0));
    let client_done = Arc::new(Notify::new());
    let mut tasks = JoinSet::new();
    let mut result = Ok(());

    loop {
        while tasks.try_join_next().is_some() {}

        let is_idle = active_clients.load(Ordering::Acquire) == 0;
        let idle_timer = idle_timeout.filter(|_| is_idle).map(tokio::time::sleep);
        let deadline = idle_timer.as_ref().map(tokio::time::Sleep::deadline);
        let accept_result = tokio::select! {
            biased;
            () = async {
                if let Some(token) = &shutdown {
                    token.cancelled().await;
                }
            }, if shutdown.is_some() => break,
            accepted = accept_verified_with(&mut accept, verify_peer_uid, deadline) => accepted,
            () = async {
                if let Some(timer) = idle_timer {
                    timer.await;
                }
            }, if deadline.is_some() => break,
            () = client_done.notified(), if !is_idle && idle_timeout.is_some() => continue,
        };

        let stream = match accept_result {
            Ok(stream) => stream,
            Err(err) => {
                result = Err(err);
                break;
            }
        };

        let fut = on_connection(stream);
        active_clients.fetch_add(1, Ordering::AcqRel);
        let task_clients = Arc::clone(&active_clients);
        let task_done = Arc::clone(&client_done);
        _ = tasks.spawn(async move {
            let _guard = ClientGuard {
                active_clients: task_clients,
                client_done: task_done,
            };
            fut.await;
        });
    }

    tasks.shutdown().await;
    result
}

/// Accepts the next Unix domain socket connection from `listener` whose peer UID matches the
/// current effective user ID.
///
/// Connections failing [`verify_peer_uid`] are dropped without returning. Transient accept errors
/// (see [`is_transient_accept_error`]) are retried after a short backoff clamped to `deadline`
/// when provided, keeping retries inside the future so callers using `tokio::select!` do not
/// reset an idle timer.
pub async fn accept_verified(
    listener: &UnixListener,
    deadline: Option<Instant>,
) -> io::Result<UnixStream> {
    accept_verified_with(
        || async { listener.accept().await.map(|(stream, _)| stream) },
        verify_peer_uid,
        deadline,
    )
    .await
}

// Keep retries inside the accept future so they cannot restart the idle timer.
async fn accept_verified_with<A>(
    mut accept: impl FnMut() -> A,
    mut verify_peer: impl FnMut(&UnixStream) -> io::Result<()>,
    deadline: Option<Instant>,
) -> io::Result<UnixStream>
where
    A: Future<Output = io::Result<UnixStream>>,
{
    loop {
        match accept().await {
            Ok(stream) if verify_peer(&stream).is_ok() => return Ok(stream),
            Ok(_) => tokio::task::yield_now().await,
            Err(err) if is_transient_accept_error(&err) => {
                // Give a queued client one last chance when backoff spans the deadline.
                let now = Instant::now();
                let retry = now + TRANSIENT_ACCEPT_BACKOFF;
                let retry = deadline.map_or(retry, |end| end.min(retry));
                if retry <= now {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep_until(retry).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Returns `true` when `err` is a transient `accept` error that should be retried after a short
/// backoff rather than terminating the accept loop.
#[must_use]
pub fn is_transient_accept_error(err: &io::Error) -> bool {
    matches!(
        Errno::from_io_error(err),
        Some(
            Errno::CONNABORTED
                | Errno::CONNRESET
                | Errno::INTR
                | Errno::AGAIN
                | Errno::MFILE
                | Errno::NFILE
                | Errno::NOBUFS
                | Errno::NOMEM
        )
    )
}

struct ClientGuard {
    active_clients: Arc<AtomicUsize>,
    client_done: Arc<Notify>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.active_clients.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.client_done.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{OpenOptions, Permissions};
    use std::io::{self, ErrorKind};
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use rustix::io::Errno;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{UnixListener, UnixStream};
    use tokio_util::sync::CancellationToken;

    use super::{
        accept_verified, accept_verified_with, bind_private_unix_listener, connect_verified,
        is_transient_accept_error, lock_path_for, serve_connections, serve_unix_socket,
        socket_parent_dir, verify_peer_uid, verify_peer_uid_expected,
    };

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
    async fn socket_guard_drop_unlocks_even_with_cloned_lock_fd() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("cloned-fd.sock");

        let (listener, guard) =
            bind_private_unix_listener(&sock_path).expect("bind initial listener");
        let cloned_lock_fd = guard.lock_file.0.try_clone().expect("clone lock fd");

        drop(listener);
        drop(guard);

        let (rebound_listener, rebound_guard) = bind_private_unix_listener(&sock_path)
            .expect("rebind should succeed while cloned lock fd is still open");
        drop(rebound_listener);
        drop(rebound_guard);
        drop(cloned_lock_fd);
    }

    #[tokio::test]
    async fn socket_guard_unlink_socket_rejects_connects_and_holds_lock_with_duped_listener_fd() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("duped-listener.sock");

        let (listener, mut guard) =
            bind_private_unix_listener(&sock_path).expect("bind initial listener");
        let duped_listener_fd = rustix::io::dup(&listener).expect("dup listener fd");

        drop(listener);
        guard.unlink_socket();

        let connect_err = connect_verified(&sock_path)
            .await
            .expect_err("connect should fail with NotFound after unlink_socket");
        assert_eq!(connect_err.kind(), ErrorKind::NotFound);

        let rebind_err = bind_private_unix_listener(&sock_path)
            .expect_err("rebind should fail while SocketGuard holds the companion lock");
        assert_eq!(rebind_err.kind(), ErrorKind::AddrInUse);

        drop(guard);

        let (rebound_listener, rebound_guard) = bind_private_unix_listener(&sock_path)
            .expect("rebind should succeed after SocketGuard drops");
        drop(rebound_listener);
        drop(rebound_guard);
        drop(duped_listener_fd);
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
    async fn bind_private_unix_listener_rejects_symlink_lock_file() {
        let dir = tempdir().expect("tempdir");
        let target = dir.path().join("victim");
        std::fs::write(&target, "keep").expect("write target");
        std::fs::set_permissions(&target, Permissions::from_mode(0o644))
            .expect("set target permissions");

        let sock_path = dir.path().join("daemon.sock");
        let lock_path = lock_path_for(&sock_path);
        symlink(&target, &lock_path).expect("create symlink at lock path");

        let err = bind_private_unix_listener(&sock_path)
            .expect_err("symlink lock path must not be followed");
        assert_eq!(Errno::from_io_error(&err), Some(Errno::LOOP));
        assert_mode(&target, 0o644);
        assert!(!sock_path.exists());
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
    async fn bind_private_unix_listener_tightens_loose_parent_and_rejects_symlink_or_file_parent() {
        let dir = tempdir().expect("tempdir");

        let loose_parent = dir.path().join("loose-parent");
        std::fs::create_dir(&loose_parent).expect("create loose parent");
        std::fs::set_permissions(&loose_parent, Permissions::from_mode(0o755)).expect("chmod 0755");
        let loose_sock = loose_parent.join("daemon.sock");
        let (listener, guard) = bind_private_unix_listener(&loose_sock)
            .expect("loose owned parent should be tightened");
        assert_mode(&loose_parent, 0o700);
        drop(listener);
        drop(guard);

        let target_dir = dir.path().join("target-parent");
        std::fs::create_dir(&target_dir).expect("create target parent");
        std::fs::set_permissions(&target_dir, Permissions::from_mode(0o700)).expect("chmod 0700");
        let link_parent = dir.path().join("link-parent");
        symlink(&target_dir, &link_parent).expect("create symlink parent");
        let link_sock = link_parent.join("daemon.sock");
        let companion_lock = lock_path_for(&link_sock);

        let err = bind_private_unix_listener(&link_sock)
            .expect_err("symlink parent directory must be rejected");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(!link_sock.exists(), "socket must not be created");
        assert!(!companion_lock.exists(), "lock file must not be created");

        let file_parent = dir.path().join("file-parent");
        std::fs::write(&file_parent, "not a dir").expect("write regular file parent");
        let file_sock = file_parent.join("daemon.sock");
        let file_err = bind_private_unix_listener(&file_sock)
            .expect_err("regular file parent directory must be rejected");
        assert_eq!(file_err.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn socket_parent_dir_maps_bare_filename_to_current_dir() {
        let cases = [
            ("bare filename", "daemon.sock", Some(".")),
            ("current-dir relative", "./daemon.sock", Some(".")),
            ("nested relative", "sub/daemon.sock", Some("sub")),
            ("absolute path", "/tmp/ox/daemon.sock", Some("/tmp/ox")),
            ("root path", "/", None),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                socket_parent_dir(Path::new(input)),
                expected.map(Path::new),
                "case `{label}`"
            );
        }
    }

    #[tokio::test]
    async fn connect_verified_and_accept_verified_roundtrip_over_private_socket() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("verified.sock");
        let (listener, _guard) = bind_private_unix_listener(&sock_path).expect("bind listener");

        let (client_res, server_res) = tokio::join!(
            connect_verified(&sock_path),
            accept_verified(&listener, None)
        );
        let mut client = client_res.expect("connect_verified should succeed");
        let mut server = server_res.expect("accept_verified should succeed");

        client.write_all(b"ok").await.expect("write payload");
        let mut buf = [0u8; 2];
        server.read_exact(&mut buf).await.expect("read payload");
        assert_eq!(&buf, b"ok");

        let missing = connect_verified(&dir.path().join("missing.sock"))
            .await
            .expect_err("missing socket must fail");
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn accept_verified_with_drops_unauthorized_peer_and_returns_authorized_peer() {
        let (mut unauth_client, unauth_server) = UnixStream::pair().expect("unauth pair");
        let (mut auth_client, auth_server) = UnixStream::pair().expect("auth pair");
        let mut incoming = [Ok(unauth_server), Ok(auth_server)].into_iter();
        let wrong_uid = rustix::process::geteuid().as_raw().wrapping_add(1);
        let mut expected_uid_iter = [wrong_uid, rustix::process::geteuid().as_raw()].into_iter();

        let mut accepted = accept_verified_with(
            move || std::future::ready(incoming.next().expect("remaining stream")),
            move |stream| {
                verify_peer_uid_expected(stream, expected_uid_iter.next().expect("expected uid"))
            },
            None,
        )
        .await
        .expect("accept authorized peer");

        let mut unauth_buf = [0u8; 1];
        assert_eq!(
            unauth_client
                .read(&mut unauth_buf)
                .await
                .expect("read from rejected peer"),
            0,
            "rejected peer must be dropped and observe EOF"
        );

        auth_client.write_all(b"ok").await.expect("write from auth");
        let mut auth_buf = [0u8; 2];
        accepted
            .read_exact(&mut auth_buf)
            .await
            .expect("read from accepted authorized peer");
        assert_eq!(&auth_buf, b"ok");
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

    #[test]
    fn transient_accept_error_classification() {
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            Errno::CONNABORTED.raw_os_error()
        )));
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            Errno::MFILE.raw_os_error()
        )));
        assert!(!is_transient_accept_error(&io::Error::from_raw_os_error(
            Errno::BADF.raw_os_error()
        )));
    }

    #[tokio::test]
    async fn serve_unix_socket_handles_clients_and_exits_on_idle_timeout() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("idle.sock");
        let (listener, _guard) = bind_private_unix_listener(&sock_path).expect("bind listener");

        let server = tokio::spawn(serve_unix_socket(
            listener,
            Some(Duration::from_millis(80)),
            None,
            |mut stream| async move {
                let mut buf = [0u8; 4];
                if stream.read_exact(&mut buf).await.is_ok() {
                    _ = stream.write_all(&buf).await;
                }
            },
        ));

        let mut client = UnixStream::connect(&sock_path)
            .await
            .expect("connect client");
        client.write_all(b"ping").await.expect("write ping");
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.expect("read reply");
        assert_eq!(&reply, b"ping");
        drop(client);

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server should exit after idle timeout")
            .expect("join server")
            .expect("server ok");
    }

    #[tokio::test(start_paused = true)]
    async fn serve_unix_socket_accepts_a_waiting_client_at_the_idle_deadline() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("deadline.sock");
        let (listener, _guard) = bind_private_unix_listener(&sock_path).expect("bind listener");
        let idle_timeout = Duration::from_millis(10);

        let server = serve_unix_socket(
            listener,
            Some(idle_timeout),
            None,
            |mut stream| async move {
                stream.write_all(b"ok").await.expect("write reply");
            },
        );
        tokio::pin!(server);

        let mut client = queue_client(&sock_path, &mut server).await;
        tokio::time::sleep(idle_timeout).await;

        let resumed = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server should exit after idle timeout")
            .expect("server ok");
        assert!(resumed.elapsed() >= idle_timeout);
        let mut reply = [0; 2];
        client.read_exact(&mut reply).await.expect("read reply");
        assert_eq!(&reply, b"ok");
    }

    #[tokio::test(start_paused = true)]
    async fn accepts_a_waiting_client_when_backoff_overlaps_the_idle_deadline() {
        let (mut client, stream) = UnixStream::pair().expect("socket pair");
        let mut attempts = [Err(Errno::MFILE.into()), Ok(stream)].into_iter();
        let server = serve_connections(
            move || std::future::ready(attempts.next().unwrap_or_else(|| Err(Errno::MFILE.into()))),
            Some(Duration::from_millis(5)),
            None,
            |mut stream| async move {
                stream.write_all(b"ok").await.expect("write reply");
            },
        );
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("idle shutdown")
            .expect("server ok");
        let mut reply = [0; 2];
        client.read_exact(&mut reply).await.expect("read reply");
        assert_eq!(&reply, b"ok");
    }

    #[tokio::test(start_paused = true)]
    async fn transient_accept_errors_do_not_extend_the_idle_timeout() {
        let idle_timeout = Duration::from_millis(30);
        let server = serve_connections(
            || std::future::ready(Err(Errno::MFILE.into())),
            Some(idle_timeout),
            None,
            |_| -> std::future::Ready<()> { panic!("unexpected connection") },
        );

        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("accept errors should not prevent idle shutdown")
            .expect("transient errors should not terminate the server");
        assert!(started.elapsed() >= idle_timeout);
    }

    #[tokio::test]
    async fn serve_unix_socket_shuts_down_before_accepting_a_waiting_client() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("shutdown.sock");
        let (listener, _guard) = bind_private_unix_listener(&sock_path).expect("bind listener");
        let shutdown = CancellationToken::new();

        let server = serve_unix_socket(
            listener,
            None,
            Some(shutdown.clone()),
            |_| -> std::future::Ready<()> { panic!("accepted a client after shutdown") },
        );
        tokio::pin!(server);

        let _client = queue_client(&sock_path, &mut server).await;
        shutdown.cancel();

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server should exit on shutdown token")
            .expect("server ok");
    }

    #[tokio::test]
    async fn bind_private_unix_listener_retries_when_contended_lock_is_unlinked() {
        let dir = tempdir().expect("tempdir");
        let sock_path = dir.path().join("race.sock");
        let lock_path = lock_path_for(&sock_path);

        // Hold an exclusive lock on the lock file and unlink it, simulating a concurrent pruner
        // that holds the lock briefly while removing an orphan lock file.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("create lock");
        held.try_lock().expect("lock");
        assert!(
            super::lock_path_matches_fd(&lock_path, &held).expect("same inode"),
            "linked lock file should match its open fd"
        );

        std::fs::remove_file(&lock_path).expect("unlink lock while held");
        assert!(
            !super::lock_path_matches_fd(&lock_path, &held).expect("unlinked inode"),
            "unlinked lock file must not match its open fd"
        );

        // Binding should succeed by creating and locking a fresh inode even while `held` stays open.
        let (_listener, _guard) =
            bind_private_unix_listener(&sock_path).expect("bind after unlink");
        assert!(
            !super::lock_path_matches_fd(&lock_path, &held).expect("replaced inode"),
            "replaced lock file must not match the old unlinked fd"
        );
        drop(held);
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

    async fn queue_client(path: &Path, server: impl Future<Output = io::Result<()>>) -> UnixStream {
        // Keep the server suspended after its first poll so both events are ready when it resumes.
        tokio::select! {
            biased;
            result = server => panic!("server exited before the client connected: {result:?}"),
            () = std::future::ready(()) => {}
        }
        UnixStream::connect(path).await.expect("connect client")
    }
}
