//! Cross-process Unix domain socket registry and NDJSON transport for peer `ox` sessions.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ox_jsonrpc::unix::{
    SocketGuard, bind_private_unix_listener, connect_verified, lock_path_for, serve_unix_socket,
};
use ox_jsonrpc::{read_line_capped, write_message};
use ox_protocol::plugin::PeerSessionInfo;
use ox_sys::fs::{
    atomic_write_private, ensure_private_dir, list_files_with_extension,
    open_existing_private_lock_file, read_optional,
};
use ox_sys::process::is_pid_alive;
use ox_sys::xdg;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{AgentMailbox, MailboxError, SESSION_PEER_PREFIX};

/// Subdirectory under `$XDG_RUNTIME_DIR/ox` or `$XDG_STATE_HOME/ox` storing peer session records.
const PEERS_SUBDIR: &str = "peers";

/// Parent application directory name under XDG base directories.
const OX_DIR_NAME: &str = "ox";

/// Maximum accepted NDJSON wire line size (256 KiB).
const MAX_WIRE_LINE_BYTES: usize = 256 * 1024;

/// Maximum safe Unix domain socket path length (macOS `sun_path` limit is 104 bytes).
const MAX_SUN_PATH_BYTES: usize = 100;

/// Server timeout for reading a single wire request line from an accepted peer connection.
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Client timeout for a full send round-trip to a peer session socket.
const CLIENT_ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(5);

/// Client timeout for a lightweight liveness ping during peer discovery.
const PING_TIMEOUT: Duration = Duration::from_millis(200);

/// Metadata identifying the sending `ox` session on cross-process peer messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSenderMeta {
    /// Session identifier of the sending process.
    pub session_id: String,
    /// OS process identifier of the sending process.
    pub pid: u32,
    /// Working directory of the sending process.
    pub cwd: PathBuf,
    /// Git repository root enclosing `cwd`, when detected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    /// Optional human-readable session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl PeerSenderMeta {
    /// Returns the basename of [`Self::repo_root`] as UTF-8, if detected.
    #[must_use]
    pub fn repo_name(&self) -> Option<&str> {
        repo_name(self.repo_root.as_deref())
    }
}

/// Persisted discovery record for a running `ox` session peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSessionRecord {
    /// Unique session identifier.
    pub session_id: String,
    /// OS process identifier.
    pub pid: u32,
    /// Path to the session's Unix domain socket.
    pub socket_path: PathBuf,
    /// Working directory of the session.
    pub cwd: PathBuf,
    /// Git repository root enclosing `cwd`, when detected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    /// Optional human-readable session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Session startup timestamp in Unix epoch milliseconds.
    pub started_at_ms: i64,
}

impl PeerSessionRecord {
    /// Returns the addressable mailbox peer identifier (`session:<id>`) for this session.
    #[must_use]
    pub fn peer_id(&self) -> String {
        format!("{SESSION_PEER_PREFIX}{}", self.session_id)
    }

    /// Returns the basename of [`Self::repo_root`] as UTF-8, if detected.
    #[must_use]
    pub fn repo_name(&self) -> Option<&str> {
        repo_name(self.repo_root.as_deref())
    }

    /// Converts this registry record into the plugin protocol [`PeerSessionInfo`] DTO.
    #[must_use]
    pub fn to_peer_session_info(&self) -> PeerSessionInfo {
        PeerSessionInfo {
            peer_id: self.peer_id(),
            session_id: self.session_id.clone(),
            pid: self.pid,
            cwd: self.cwd.clone(),
            repo_root: self.repo_root.clone(),
            title: self.title.clone(),
        }
    }
}

fn repo_name(repo_root: Option<&Path>) -> Option<&str> {
    repo_root
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
}

/// Combined snapshot of in-process mailbox peers and live cross-process `ox` sessions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PeerList {
    /// In-process peer identifiers registered in the local [`AgentMailbox`].
    pub local: Vec<String>,
    /// Live cross-process `ox` sessions discovered via the local peer registry.
    pub sessions: Vec<PeerSessionRecord>,
}

impl PeerList {
    /// Returns all addressable peer identifiers (local and `session:<id>`) in sorted order.
    #[must_use]
    pub fn all_peer_ids(&self) -> Vec<String> {
        let mut peers = Vec::with_capacity(self.local.len() + self.sessions.len());
        peers.extend(self.local.iter().cloned());
        peers.extend(self.sessions.iter().map(PeerSessionRecord::peer_id));
        peers.sort();
        peers.dedup();
        peers
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PeerWireRequest {
    Ping,
    Send { from: PeerSenderMeta, body: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PeerWireResponse {
    Ok { message_id: u64 },
    Error { code: String, message: String },
}

/// Local filesystem directory storing active `ox` session peer records and Unix sockets.
#[derive(Debug, Clone)]
pub struct PeerRegistry {
    dir: PathBuf,
}

impl PeerRegistry {
    /// Resolves the default peer registry directory (`$XDG_RUNTIME_DIR/ox/peers`, falling back to
    /// `$XDG_STATE_HOME/ox/peers`).
    pub fn default_registry() -> io::Result<Self> {
        let base = xdg::runtime_dir().or_else(xdg::state_home).ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "cannot resolve peer registry directory: XDG_RUNTIME_DIR, XDG_STATE_HOME, and HOME are unset",
            )
        })?;
        Ok(Self::new(base.join(OX_DIR_NAME).join(PEERS_SUBDIR)))
    }

    /// Creates a [`PeerRegistry`] rooted at an explicit directory (primarily for tests).
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Returns the directory holding peer JSON records and Unix sockets.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the JSON record path for `session_id`.
    #[must_use]
    pub fn record_path(&self, session_id: &str) -> PathBuf {
        self.dir.join(format!("{session_id}.json"))
    }

    /// Returns the Unix domain socket path for `session_id`, falling back to a 16-hex-char
    /// SHA-256 hash when the full path would exceed the 100-byte macOS `sun_path` guard.
    #[must_use]
    pub fn socket_path(&self, session_id: &str) -> PathBuf {
        let direct = self.dir.join(format!("{session_id}.sock"));
        if direct.as_os_str().as_encoded_bytes().len() <= MAX_SUN_PATH_BYTES {
            return direct;
        }
        let digest = Sha256::digest(session_id.as_bytes());
        let mut short_hex = String::with_capacity(16);
        for byte in &digest[..8] {
            _ = write!(short_hex, "{byte:02x}");
        }
        self.dir.join(format!("{short_hex}.sock"))
    }

    /// Reads the persisted [`PeerSessionRecord`] for `session_id`, if present and valid.
    pub fn read_record(&self, session_id: &str) -> io::Result<Option<PeerSessionRecord>> {
        if !is_safe_session_id(session_id) {
            return Ok(None);
        }
        let path = self.record_path(session_id);
        let Some(content) = read_optional(&path)? else {
            return Ok(None);
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
    }

    /// Removes stale record, socket, and unlocked companion `.lock` files for `session_id`, and
    /// sweeps any orphaned `*.sock.lock` files in the registry directory.
    pub fn prune_stale(&self, session_id: &str, socket_path: Option<&Path>) {
        let record_path = is_safe_session_id(session_id).then(|| self.record_path(session_id));
        let target_socket = socket_path
            .map(Path::to_path_buf)
            .or_else(|| is_safe_session_id(session_id).then(|| self.socket_path(session_id)));
        remove_stale_files(record_path.as_deref(), target_socket.as_deref());
        prune_orphaned_lock_files(&self.dir);
    }

    /// Scans the registry for live `ox` sessions, pruning stale entries whose PID is dead or
    /// whose socket returns `NotFound` / `ConnectionRefused`.
    pub async fn discover_live(&self) -> io::Result<Vec<PeerSessionRecord>> {
        let files = list_files_with_extension(&self.dir, "json")?;
        let mut live = Vec::new();

        for path in files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<PeerSessionRecord>(&raw) else {
                continue;
            };

            if !is_pid_alive(record.pid) {
                remove_stale_files(Some(&path), Some(&record.socket_path));
                continue;
            }

            if !record.socket_path.exists() {
                remove_stale_files(Some(&path), Some(&record.socket_path));
                continue;
            }

            match ping_socket(&record.socket_path, PING_TIMEOUT).await {
                Ok(()) => live.push(record),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    remove_stale_files(Some(&path), Some(&record.socket_path));
                }
                Err(err) => {
                    tracing::debug!(
                        session_id = %record.session_id,
                        error = %err,
                        "skipping unresponsive peer session during discovery"
                    );
                }
            }
        }

        prune_orphaned_lock_files(&self.dir);
        live.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Ok(live)
    }

    /// Sends a peer message to `target_session_id` over its registered Unix domain socket.
    pub async fn send_message(
        &self,
        target_session_id: &str,
        from: PeerSenderMeta,
        body: String,
    ) -> Result<u64, MailboxError> {
        if body.trim().is_empty() {
            return Err(MailboxError::EmptyBody);
        }
        let peer = format!("{SESSION_PEER_PREFIX}{target_session_id}");
        if !is_safe_session_id(target_session_id) {
            return Err(MailboxError::UnknownPeer(peer));
        }

        let record = match self.read_record(target_session_id) {
            Ok(Some(record)) => record,
            Ok(None) => return Err(MailboxError::UnknownPeer(peer)),
            Err(err) => {
                return Err(MailboxError::UnreachablePeer {
                    peer,
                    reason: format!("failed to read peer record: {err}"),
                });
            }
        };

        if !is_pid_alive(record.pid) {
            self.prune_stale(target_session_id, Some(&record.socket_path));
            return Err(MailboxError::UnreachablePeer {
                peer,
                reason: "session process is no longer running".to_owned(),
            });
        }

        let req = PeerWireRequest::Send { from, body };
        match send_wire_request(&record.socket_path, &req, CLIENT_ROUNDTRIP_TIMEOUT).await {
            Ok(PeerWireResponse::Ok { message_id }) => Ok(message_id),
            Ok(PeerWireResponse::Error { code, message }) => Err(MailboxError::UnreachablePeer {
                peer,
                reason: format!("{code}: {message}"),
            }),
            Err(err) => {
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) {
                    self.prune_stale(target_session_id, Some(&record.socket_path));
                }
                Err(MailboxError::UnreachablePeer {
                    peer,
                    reason: err.to_string(),
                })
            }
        }
    }
}

/// Bridges an [`AgentMailbox`] to discover and message peer `ox` sessions across processes.
#[derive(Debug, Clone)]
pub struct PeerBridge {
    registry: PeerRegistry,
    local_sender: PeerSenderMeta,
}

impl PeerBridge {
    /// Creates a [`PeerBridge`] using `registry` and `local_sender` for outgoing mail.
    #[must_use]
    pub const fn new(registry: PeerRegistry, local_sender: PeerSenderMeta) -> Self {
        Self {
            registry,
            local_sender,
        }
    }

    /// Returns the underlying [`PeerRegistry`].
    #[must_use]
    pub const fn registry(&self) -> &PeerRegistry {
        &self.registry
    }

    /// Returns metadata describing the local sending session.
    #[must_use]
    pub const fn local_sender(&self) -> &PeerSenderMeta {
        &self.local_sender
    }

    /// Discovers live peer sessions other than this process's own session.
    pub async fn discover_other_sessions(&self) -> Vec<PeerSessionRecord> {
        match self.registry.discover_live().await {
            Ok(records) => records
                .into_iter()
                .filter(|record| record.session_id != self.local_sender.session_id)
                .collect(),
            Err(err) => {
                tracing::debug!(error = %err, "failed to discover live peer sessions");
                Vec::new()
            }
        }
    }

    /// Sends `body` to the running `ox` session identified by `target_session_id`.
    pub async fn send_to_session(
        &self,
        target_session_id: &str,
        body: String,
    ) -> Result<u64, MailboxError> {
        self.registry
            .send_message(target_session_id, self.local_sender.clone(), body)
            .await
    }
}

/// Active Unix socket listener and registry entry for a running `ox` session.
///
/// Cleans up its socket and JSON discovery record on [`Self::shutdown`] and [`Drop`].
#[derive(Debug)]
pub struct PeerSessionHandle {
    registry: PeerRegistry,
    mailbox: Arc<AgentMailbox>,
    record: PeerSessionRecord,
    record_path: PathBuf,
    socket_guard: Option<SocketGuard>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl PeerSessionHandle {
    /// Binds a private Unix socket, writes the peer discovery record, attaches a [`PeerBridge`]
    /// to `mailbox`, and spawns the inbound accept loop.
    pub fn start(
        registry: PeerRegistry,
        mailbox: Arc<AgentMailbox>,
        target_peer_id: impl Into<String>,
        session_id: impl Into<String>,
        cwd: PathBuf,
        title: Option<String>,
    ) -> io::Result<Self> {
        let session_id = session_id.into();
        if !is_safe_session_id(&session_id) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid session id for peer IPC: `{session_id}`"),
            ));
        }

        ensure_private_dir(registry.dir())?;
        let record_path = registry.record_path(&session_id);
        let socket_path = registry.socket_path(&session_id);

        let (listener, socket_guard) = bind_private_unix_listener(&socket_path)?;

        let repo_root = detect_repo_root(&cwd);
        let pid = std::process::id();
        let record = PeerSessionRecord {
            session_id: session_id.clone(),
            pid,
            socket_path,
            cwd: cwd.clone(),
            repo_root: repo_root.clone(),
            title: title.clone(),
            started_at_ms: crate::sqlite::now_millis(),
        };

        let serialized = serde_json::to_vec(&record)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        atomic_write_private(&record_path, &serialized)?;

        let sender_meta = PeerSenderMeta {
            session_id,
            pid,
            cwd,
            repo_root,
            title,
        };
        let bridge = Arc::new(PeerBridge::new(registry.clone(), sender_meta));
        mailbox.set_peer_bridge(Some(bridge));

        let cancel = CancellationToken::new();
        let loop_cancel = cancel.clone();
        let target_peer_id = target_peer_id.into();
        let loop_mailbox = Arc::clone(&mailbox);
        let task = tokio::spawn(async move {
            if let Err(err) = serve_unix_socket(listener, None, Some(loop_cancel), move |stream| {
                let mailbox = Arc::clone(&loop_mailbox);
                let target_peer_id = target_peer_id.clone();
                async move {
                    handle_connection(stream, mailbox, &target_peer_id).await;
                }
            })
            .await
            {
                tracing::debug!(error = %err, "peer IPC accept loop exited with error");
            }
        });

        Ok(Self {
            registry,
            mailbox,
            record,
            record_path,
            socket_guard: Some(socket_guard),
            cancel,
            task: Some(task),
        })
    }

    /// Returns the persisted discovery record for this session.
    #[must_use]
    pub const fn record(&self) -> &PeerSessionRecord {
        &self.record
    }

    /// Updates the active session identifier and title in the peer registry record and attached
    /// [`PeerBridge`], preserving the listening socket, PID, and start timestamp.
    pub fn update_session(
        &mut self,
        session_id: impl Into<String>,
        title: Option<String>,
    ) -> io::Result<()> {
        let session_id = session_id.into();
        if !is_safe_session_id(&session_id) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid session id for peer IPC: `{session_id}`"),
            ));
        }

        ensure_private_dir(self.registry.dir())?;
        let new_record_path = self.registry.record_path(&session_id);
        let updated = PeerSessionRecord {
            session_id: session_id.clone(),
            pid: self.record.pid,
            socket_path: self.record.socket_path.clone(),
            cwd: self.record.cwd.clone(),
            repo_root: self.record.repo_root.clone(),
            title: title.clone(),
            started_at_ms: self.record.started_at_ms,
        };

        let serialized = serde_json::to_vec(&updated)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        atomic_write_private(&new_record_path, &serialized)?;

        if new_record_path != self.record_path && self.is_record_owned(&self.record_path) {
            _ = fs::remove_file(&self.record_path);
        }

        self.record = updated;
        self.record_path = new_record_path;

        let sender_meta = PeerSenderMeta {
            session_id,
            pid: self.record.pid,
            cwd: self.record.cwd.clone(),
            repo_root: self.record.repo_root.clone(),
            title,
        };
        let bridge = Arc::new(PeerBridge::new(self.registry.clone(), sender_meta));
        self.mailbox.set_peer_bridge(Some(bridge));
        Ok(())
    }

    /// Cancels the accept loop, awaits task completion, and removes the record and socket files.
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            _ = task.await;
        }
        self.cleanup_files();
    }

    fn is_record_owned(&self, path: &Path) -> bool {
        matches!(
            read_optional(path),
            Ok(Some(raw))
                if serde_json::from_str::<PeerSessionRecord>(&raw).is_ok_and(|record| {
                    record.pid == self.record.pid
                        && record.started_at_ms == self.record.started_at_ms
                })
        )
    }

    fn cleanup_files(&mut self) {
        if self.is_record_owned(&self.record_path) {
            _ = fs::remove_file(&self.record_path);
        }
        _ = self.socket_guard.take();
    }
}

impl Drop for PeerSessionHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.cleanup_files();
    }
}

/// Detects the enclosing Git repository root for `cwd` by walking ancestors for `.git` (either a
/// directory or a worktree pointer file).
#[must_use]
pub fn detect_repo_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

fn is_safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && !session_id.contains('/')
        && !session_id.contains('\\')
        && !session_id.contains("..")
        && !session_id.contains('\0')
}

fn remove_stale_files(record_path: Option<&Path>, socket_path: Option<&Path>) {
    if let Some(record) = record_path {
        _ = fs::remove_file(record);
    }
    if let Some(socket) = socket_path {
        _ = fs::remove_file(socket);
        try_remove_unlocked_lock_file(&lock_path_for(socket));
    }
}

fn try_remove_unlocked_lock_file(lock_path: &Path) {
    let Ok(file) = open_existing_private_lock_file(lock_path) else {
        return;
    };
    if file.try_lock().is_ok() {
        let same_inode = file
            .metadata()
            .and_then(|fd_meta| {
                fs::symlink_metadata(lock_path).map(|path_meta| {
                    path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino()
                })
            })
            .unwrap_or(false);
        if same_inode {
            _ = fs::remove_file(lock_path);
        }
        // Unlock before close: concurrent `posix_spawn` briefly refs the open file description.
        _ = file.unlock();
    }
}

fn prune_orphaned_lock_files(dir: &Path) {
    let Ok(lock_files) = list_files_with_extension(dir, "lock") else {
        return;
    };
    for lock_path in lock_files {
        let socket_path = lock_path.with_extension("");
        if !socket_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sock"))
        {
            continue;
        }
        if socket_path.exists() {
            continue;
        }
        try_remove_unlocked_lock_file(&lock_path);
    }
}

async fn handle_connection(
    mut stream: UnixStream,
    mailbox: Arc<AgentMailbox>,
    target_peer_id: &str,
) {
    let (read_half, mut write_half) = stream.split();
    let mut reader = BufReader::new(read_half);
    let line = match tokio::time::timeout(
        SERVER_READ_TIMEOUT,
        read_line_capped(&mut reader, MAX_WIRE_LINE_BYTES),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return,
        Ok(Err(err)) => {
            _ = write_message(
                &mut write_half,
                &PeerWireResponse::Error {
                    code: "bad_request".to_owned(),
                    message: err.to_string(),
                },
            )
            .await;
            return;
        }
        Err(_) => {
            _ = write_message(
                &mut write_half,
                &PeerWireResponse::Error {
                    code: "timeout".to_owned(),
                    message: "timed out reading request".to_owned(),
                },
            )
            .await;
            return;
        }
    };

    let response = match serde_json::from_str::<PeerWireRequest>(&line) {
        Ok(PeerWireRequest::Ping) => PeerWireResponse::Ok { message_id: 0 },
        Ok(PeerWireRequest::Send { from, body }) => {
            match mailbox.deliver_external(target_peer_id, from, body) {
                Ok(msg) => PeerWireResponse::Ok { message_id: msg.id },
                Err(err) => PeerWireResponse::Error {
                    code: "delivery_failed".to_owned(),
                    message: err.to_string(),
                },
            }
        }
        Err(err) => PeerWireResponse::Error {
            code: "bad_request".to_owned(),
            message: format!("invalid request JSON: {err}"),
        },
    };

    _ = write_message(&mut write_half, &response).await;
}

async fn ping_socket(socket_path: &Path, timeout: Duration) -> io::Result<()> {
    match send_wire_request(socket_path, &PeerWireRequest::Ping, timeout).await? {
        PeerWireResponse::Ok { .. } => Ok(()),
        PeerWireResponse::Error { code, message } => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("{code}: {message}"),
        )),
    }
}

async fn send_wire_request(
    socket_path: &Path,
    request: &PeerWireRequest,
    timeout: Duration,
) -> io::Result<PeerWireResponse> {
    tokio::time::timeout(timeout, async {
        let mut stream = connect_verified(socket_path).await?;
        write_message(&mut stream, request).await?;

        let (read_half, _write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        let line = read_line_capped(&mut reader, MAX_WIRE_LINE_BYTES)
            .await?
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "peer closed connection before replying",
                )
            })?;
        serde_json::from_str(&line).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
    })
    .await
    .map_err(|_| io::Error::new(ErrorKind::TimedOut, "peer IPC request timed out"))?
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::try_remove_unlocked_lock_file;

    #[test]
    fn try_remove_unlocked_lock_file_refuses_symlinks_and_removes_regular_files() {
        let dir = tempdir().expect("tempdir");
        let target = dir.path().join("target.txt");
        fs::write(&target, b"keep").expect("write target");
        let link = dir.path().join("peer.sock.lock");
        symlink(&target, &link).expect("create symlink");

        try_remove_unlocked_lock_file(&link);
        assert!(
            link.symlink_metadata().is_ok(),
            "symlink lock path must not be removed"
        );
        assert_eq!(fs::read(&target).expect("target intact"), b"keep");

        let regular = dir.path().join("orphan.sock.lock");
        fs::write(&regular, b"").expect("write regular lock");
        try_remove_unlocked_lock_file(&regular);
        assert!(
            !regular.exists(),
            "unlocked regular lock file must be removed"
        );
    }
}
