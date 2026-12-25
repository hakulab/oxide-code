//! Out-of-process core filesystem and shell tools plugin for `oxide-code`.
//!
//! Serves concurrent NDJSON-RPC 2.0 `tool/call` requests over stdio with a shared `FileTracker`,
//! background bash task management, and `$/cancelRequest` process-group cancellation.

mod bash;
mod display;
mod edit;
mod file_tracker;
mod glob;
mod grep;
mod read;
mod sandbox;
mod server;
mod tasks;
#[cfg(test)]
pub(crate) mod test_support;
mod write;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobMatcher};
use ox_jsonrpc::NotificationSender;
use ox_protocol::plugin::FileChangeSnapshot;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tempfile::TempPath;
use tokio::io::{AsyncWriteExt as _, BufWriter};
use tokio::sync::MutexGuard as AsyncMutexGuard;
use tokio_util::sync::CancellationToken;

pub use self::server::serve;

pub(crate) use self::display::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, lang_from_path,
    sanitize_single_line, truncate_display_text,
};
pub(crate) use self::file_tracker::{FileStamp, FileTracker};
pub(crate) use self::sandbox::SandboxRuntime;
pub(crate) use self::tasks::BackgroundTaskStore;

/// Maximum tool output size in bytes before truncation.
pub(crate) const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Suffix appended when tool output exceeds [`MAX_OUTPUT_BYTES`].
pub(crate) const TRUNCATION_NOTICE: &str = "\n... [output truncated]";

/// Maximum prefix size inspected for NUL bytes to reject binary files.
pub(crate) const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Byte budget reserved for the truncation footer in search tool outputs.
pub(crate) const TRUNCATION_FOOTER_RESERVE: usize = 128;

/// Maximum pre-edit file size in bytes captured in a staged snapshot.
pub(crate) const MAX_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;

/// Version-control metadata directories always skipped by file walks.
const VCS_DIRS: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

/// Maximum directory traversal depth for `glob` and `grep`.
const MAX_WALK_DEPTH: usize = 64;

/// Error returned when a tool cannot be resolved or executed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolError {
    /// The caller cancelled the request before the tool committed its effects.
    #[error("request cancelled")]
    Cancelled,

    /// Tool arguments failed deserialization or validation.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    /// Underlying filesystem or process I/O error.
    #[error("I/O error: {0}")]
    Io(#[source] io::Error),

    /// Underlying filesystem I/O error associated with a target path.
    #[error("I/O error: {path}: {source}")]
    PathIo { path: String, source: io::Error },

    /// A tool precondition failed (for example, read-before-edit or ambiguous match).
    #[error("{0}")]
    PreconditionFailed(String),
}

impl ToolError {
    /// Constructs [`ToolError::PathIo`], escaping any control characters in `path`.
    pub(crate) fn path_io(path: &str, source: io::Error) -> Self {
        let path = if path.chars().any(char::is_control) {
            let mut escaped = String::with_capacity(path.len());
            for ch in path.chars() {
                if ch.is_control() {
                    escaped.extend(ch.escape_default());
                } else {
                    escaped.push(ch);
                }
            }
            escaped
        } else {
            path.to_owned()
        };
        Self::PathIo { path, source }
    }
}

/// Output produced by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolOutput {
    /// Textual output returned to the model.
    pub(crate) content: String,
    /// Whether the tool invocation resulted in an error.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) is_error: bool,
    /// Optional structured presentation payload for UI hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display: Option<ToolDisplay>,
    /// Pre-edit file snapshots recorded during this tool invocation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) file_changes: Vec<FileChangeSnapshot>,
}

impl ToolOutput {
    /// Creates a successful tool output.
    pub(crate) fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            display: None,
            file_changes: Vec::new(),
        }
    }

    /// Creates an error tool output.
    pub(crate) fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
        }
    }

    /// Attaches a structured [`ToolDisplay`] payload to this tool output.
    #[must_use]
    pub(crate) fn with_display(mut self, display: ToolDisplay) -> Self {
        self.display = Some(display);
        self
    }

    /// Appends a pre-edit [`FileChangeSnapshot`] to this tool output.
    #[must_use]
    pub(crate) fn with_file_change(mut self, snapshot: FileChangeSnapshot) -> Self {
        self.file_changes.push(snapshot);
        self
    }
}

/// Shared execution context passed to every tool invocation.
#[derive(Debug, Clone)]
pub(crate) struct ToolContext {
    /// Working directory used to resolve relative paths and run commands.
    pub(crate) cwd: PathBuf,
    /// Optional active session identifier forwarded from `tool/call`.
    pub(crate) session_id: Option<String>,
    /// Optional calling agent identifier forwarded from `tool/call`.
    pub(crate) agent_id: Option<String>,
    /// Shared tracker enforcing read-before-edit and external drift detection.
    pub(crate) file_tracker: Arc<FileTracker>,
    /// Shared store managing background bash tasks.
    pub(crate) tasks: Arc<BackgroundTaskStore>,
    /// Optional active OS sandbox runtime configured on `initialize`.
    pub(crate) sandbox: Option<Arc<SandboxRuntime>>,
    /// Optional out-of-band JSON-RPC notification sender for `task/*` events.
    pub(crate) notifications: Option<NotificationSender>,
    /// Cancellation token observed by long-running tools such as `bash`.
    pub(crate) cancel: CancellationToken,
    /// Detach token signaled when the host requests promoting a foreground tool to background.
    pub(crate) detach: CancellationToken,
}

impl ToolContext {
    #[cfg(test)]
    pub(crate) fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            session_id: None,
            agent_id: None,
            file_tracker: Arc::new(FileTracker::new()),
            tasks: Arc::new(BackgroundTaskStore::new()),
            sandbox: None,
            notifications: None,
            cancel: CancellationToken::new(),
            detach: CancellationToken::new(),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_detach(mut self, detach: CancellationToken) -> Self {
        self.detach = detach;
        self
    }

    /// Resolves `path` against `self.cwd` when relative, or returns it as-is when absolute.
    pub(crate) fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }

    /// Checks whether reading `path` is allowed under the active sandbox policy.
    pub(crate) fn check_read(&self, path: &Path, display_path: &str) -> Result<(), ToolError> {
        match &self.sandbox {
            Some(sandbox) => sandbox.check_read(path, display_path),
            None => Ok(()),
        }
    }

    /// Checks whether writing `path` is allowed under the active sandbox policy.
    pub(crate) fn check_write(&self, path: &Path, display_path: &str) -> Result<(), ToolError> {
        match &self.sandbox {
            Some(sandbox) => sandbox.check_write(path, display_path),
            None => Ok(()),
        }
    }
}

/// Deserializes tool arguments, mapping serde errors to [`ToolError::InvalidArgs`].
pub(crate) fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))
}

/// Validates that `path` is non-empty and resolves it against `ctx.cwd`.
pub(crate) fn resolve_non_empty_path(ctx: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    if path.trim().is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".into()));
    }
    Ok(ctx.resolve_path(path))
}

/// Resolves an optional search root path against `ctx.cwd`, returning the resolved filesystem
/// path and an optional display prefix (omitted when searching `.`).
pub(crate) fn resolve_optional_path(
    ctx: &ToolContext,
    path: Option<&str>,
) -> Result<(PathBuf, Option<String>), ToolError> {
    let Some(raw) = path else {
        return Ok((ctx.cwd.clone(), None));
    };
    if raw.trim().is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".into()));
    }
    if raw == "." || raw == "./" {
        return Ok((ctx.cwd.clone(), None));
    }
    Ok((ctx.resolve_path(raw), Some(raw.to_owned())))
}

/// Formats a path relative to a search root, prepending `base_prefix` when present and
/// normalizing separators to `/`.
pub(crate) fn format_relative_display_path(base_prefix: Option<&str>, rel: &Path) -> String {
    let path = match base_prefix {
        Some(prefix) => Path::new(prefix).join(rel),
        None => rel.to_path_buf(),
    };
    path.to_string_lossy().replace('\\', "/")
}

/// Compiles a relative glob pattern for `glob` and `grep`, rejecting absolute paths, stripping
/// leading `./` segments, and prepending `**/` to bare patterns without `/` or a leading `**`.
pub(crate) fn compile_glob_pattern(
    pattern: &str,
    field_name: &str,
) -> Result<GlobMatcher, ToolError> {
    if pattern.trim().is_empty() {
        return Err(ToolError::InvalidArgs(format!(
            "{field_name} must not be empty"
        )));
    }
    if Path::new(pattern).has_root() {
        return Err(ToolError::InvalidArgs(format!(
            "{field_name} must be a relative glob pattern (set path to the directory)"
        )));
    }

    let mut normalized = pattern;
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped;
    }
    if normalized.is_empty() {
        return Err(ToolError::InvalidArgs(format!(
            "{field_name} must not be empty"
        )));
    }

    let effective = if normalized.contains('/') || normalized.starts_with("**") {
        normalized.to_owned()
    } else {
        format!("**/{normalized}")
    };

    GlobBuilder::new(&effective)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|err| ToolError::InvalidArgs(format!("invalid glob pattern: {err}")))
}

/// Builds a deterministic `.gitignore` / `.ignore`-aware directory walker that stays on a single
/// filesystem, bounds depth, skips VCS directories, and prunes sandbox-denied entries.
pub(crate) fn build_file_walker(
    root: &Path,
    include_hidden: bool,
    sandbox: Option<Arc<SandboxRuntime>>,
) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!include_hidden)
        .require_git(false)
        .same_file_system(true)
        .max_depth(Some(MAX_WALK_DEPTH))
        .sort_by_file_path(Ord::cmp)
        .filter_entry(move |entry| {
            let vcs_ok = entry.depth() == 0
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| VCS_DIRS.contains(&name));
            if !vcs_ok {
                return false;
            }
            sandbox
                .as_ref()
                .is_none_or(|rt| !rt.is_read_denied(entry.path()))
        });
    builder
}

/// Formats a single-line display summary for search tools (`pattern` or `pattern in path`).
pub(crate) fn format_search_summary(pattern: &str, path: Option<&str>) -> Option<String> {
    let pattern = sanitize_single_line(pattern)?;
    let dir = path
        .filter(|raw| *raw != "." && *raw != "./")
        .and_then(sanitize_single_line);
    match dir {
        Some(dir) => sanitize_single_line(&format!("{pattern} in {dir}")),
        None => Some(pattern),
    }
}

/// Computes the lowercase hexadecimal SHA-256 digest of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(out, "{byte:02x}");
    }
    out
}

/// Drop-guarded staging handle for a pre-edit file snapshot.
///
/// Automatically unlinks its temporary file on drop unless [`Self::into_snapshot`] is called after
/// the file mutation commits.
pub(crate) enum StagedPreEdit {
    New,
    Oversized {
        pre_size_bytes: u64,
        pre_mode: u32,
    },
    Captured {
        temp_path: TempPath,
        pre_size_bytes: u64,
        pre_mode: u32,
    },
}

impl StagedPreEdit {
    /// Stages metadata for a newly created file that did not exist before the edit.
    pub(crate) const fn new_file() -> Self {
        Self::New
    }

    /// Stages metadata for an existing file whose pre-edit size exceeds [`MAX_SNAPSHOT_BYTES`].
    pub(crate) const fn oversized(pre_size_bytes: u64, pre_mode: u32) -> Self {
        Self::Oversized {
            pre_size_bytes,
            pre_mode,
        }
    }

    /// Stages pre-edit bytes for an existing file into a `0o600` temporary file.
    pub(crate) fn from_existing_bytes(bytes: &[u8], pre_mode: u32) -> Result<Self, ToolError> {
        let pre_size_bytes = bytes.len() as u64;
        if pre_size_bytes > MAX_SNAPSHOT_BYTES {
            return Ok(Self::oversized(pre_size_bytes, pre_mode));
        }

        let mut temp = tempfile::Builder::new()
            .prefix("ox-snap-")
            .tempfile()
            .map_err(ToolError::Io)?;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(ToolError::Io)?;
        temp.write_all(bytes).map_err(ToolError::Io)?;
        temp.flush().map_err(ToolError::Io)?;
        let temp_path = temp.into_temp_path();

        Ok(Self::Captured {
            temp_path,
            pre_size_bytes,
            pre_mode,
        })
    }

    /// Releases the staged temporary file for host ingestion after the target write commits.
    pub(crate) fn into_snapshot(
        self,
        path: PathBuf,
        post_sha256: String,
    ) -> Result<FileChangeSnapshot, ToolError> {
        match self {
            Self::New => Ok(FileChangeSnapshot {
                path,
                existed: false,
                staged_pre_path: None,
                pre_size_bytes: None,
                pre_mode: None,
                oversized: false,
                post_sha256,
            }),
            Self::Oversized {
                pre_size_bytes,
                pre_mode,
            } => Ok(FileChangeSnapshot {
                path,
                existed: true,
                staged_pre_path: None,
                pre_size_bytes: Some(pre_size_bytes),
                pre_mode: Some(pre_mode),
                oversized: true,
                post_sha256,
            }),
            Self::Captured {
                temp_path,
                pre_size_bytes,
                pre_mode,
            } => {
                let staged_pre_path = temp_path.keep().map_err(|err| ToolError::Io(err.error))?;
                Ok(FileChangeSnapshot {
                    path,
                    existed: true,
                    staged_pre_path: Some(staged_pre_path),
                    pre_size_bytes: Some(pre_size_bytes),
                    pre_mode: Some(pre_mode),
                    oversized: false,
                    post_sha256,
                })
            }
        }
    }
}

/// Destination for [`commit_tracked_write`].
pub(crate) enum WriteTarget {
    /// Path that must not already exist (created atomically without clobbering).
    New(PathBuf),
    /// Canonical path of an existing file already checked for drift.
    Existing(PathBuf),
}

/// Atomically writes the target and records its new stamp for the calling session while the
/// caller holds [`FileTracker::lock_mutations`].
///
/// Returns the canonical path of the written file and the lowercase hex SHA-256 digest of the
/// committed content.
pub(crate) async fn commit_tracked_write(
    ctx: &ToolContext,
    _mutation: &AsyncMutexGuard<'_, ()>,
    target: WriteTarget,
    display_path: &str,
    content: String,
) -> Result<(PathBuf, String), ToolError> {
    enum WriteOutcome {
        Written(PathBuf, FileStamp, String),
        AlreadyExists,
    }
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    let outcome = tokio::task::spawn_blocking(move || -> io::Result<WriteOutcome> {
        let post_sha256 = sha256_hex(content.as_bytes());
        let (file, canonical) = match target {
            WriteTarget::New(path) => match ox_sys::fs::atomic_create(&path, content) {
                Ok(file) => {
                    let canonical = path.canonicalize()?;
                    (file, canonical)
                }
                Err(err)
                    if err.kind() == io::ErrorKind::AlreadyExists
                        && path.symlink_metadata().is_ok() =>
                {
                    return Ok(WriteOutcome::AlreadyExists);
                }
                Err(err) => return Err(err),
            },
            WriteTarget::Existing(path) => {
                let file = ox_sys::fs::atomic_write(&path, content)?;
                (file, path)
            }
        };
        // Another process may already have replaced the file at this path.
        let metadata = file.metadata()?;
        let stamp = FileStamp::from_metadata(&metadata)?;
        Ok(WriteOutcome::Written(canonical, stamp, post_sha256))
    })
    .await
    .map_err(|err| ToolError::Io(io::Error::other(err)))?
    .map_err(|err| ToolError::path_io(display_path, err))?;

    let WriteOutcome::Written(canonical, stamp, post_sha256) = outcome else {
        return Err(ToolError::PreconditionFailed(format!(
            "file '{display_path}' already exists. Read it before modifying it"
        )));
    };
    ctx.file_tracker
        .insert_stamp(ctx.session_id.as_deref(), canonical.clone(), stamp);
    Ok((canonical, post_sha256))
}

/// Appends `data` into a bounded tail buffer capped at `max_bytes`, returning `true` when older
/// bytes were evicted or dropped.
pub(crate) fn push_tail_bytes(buf: &mut VecDeque<u8>, data: &[u8], max_bytes: usize) -> bool {
    if data.is_empty() || max_bytes == 0 {
        return false;
    }
    if data.len() >= max_bytes {
        let truncated = !buf.is_empty() || data.len() > max_bytes;
        buf.clear();
        buf.extend(&data[data.len() - max_bytes..]);
        return truncated;
    }
    let overflow = (buf.len() + data.len()).saturating_sub(max_bytes);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend(data);
    overflow > 0
}

/// Buffered async log file writer enforcing a hard byte cap and tolerating I/O failures.
pub(crate) struct BoundedLogWriter {
    writer: Option<BufWriter<tokio::fs::File>>,
    max_bytes: usize,
    written: usize,
    capped: bool,
    failed: bool,
}

impl BoundedLogWriter {
    pub(crate) fn new(file: tokio::fs::File, max_bytes: usize) -> Self {
        Self {
            writer: Some(BufWriter::new(file)),
            max_bytes,
            written: 0,
            capped: false,
            failed: false,
        }
    }

    pub(crate) const fn is_capped(&self) -> bool {
        self.capped
    }

    pub(crate) const fn has_failed(&self) -> bool {
        self.failed
    }

    pub(crate) async fn write_chunk(&mut self, data: &[u8]) -> bool {
        if self.failed || self.capped || data.is_empty() {
            return self.capped;
        }
        let Some(writer) = self.writer.as_mut() else {
            return self.capped;
        };

        let remaining = self.max_bytes.saturating_sub(self.written);
        let to_write = data.len().min(remaining);
        if to_write > 0 {
            if writer.write_all(&data[..to_write]).await.is_err() {
                self.writer = None;
                self.failed = true;
                return self.capped;
            }
            self.written += to_write;
        }
        if to_write < data.len() {
            self.capped = true;
        }
        self.capped
    }

    /// Writes `data` atomically only when the entire slice fits within the remaining byte budget,
    /// without marking the writer capped or writing a partial slice.
    pub(crate) async fn write_chunk_if_fits(&mut self, data: &[u8]) -> bool {
        if self.failed || self.capped || data.is_empty() {
            return false;
        }
        let remaining = self.max_bytes.saturating_sub(self.written);
        if data.len() > remaining {
            return false;
        }
        let Some(writer) = self.writer.as_mut() else {
            return false;
        };
        if writer.write_all(data).await.is_err() {
            self.writer = None;
            self.failed = true;
            return false;
        }
        self.written += data.len();
        true
    }

    pub(crate) async fn flush(&mut self) {
        if let Some(writer) = self.writer.as_mut()
            && writer.flush().await.is_err()
        {
            self.writer = None;
            self.failed = true;
        }
    }

    /// Flushes and shuts down the underlying writer, returning whether both succeeded.
    pub(crate) async fn finish(&mut self) -> bool {
        let Some(mut writer) = self.writer.take() else {
            return false;
        };
        writer.flush().await.is_ok() && writer.shutdown().await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::test_support::{assert_path_io_error_case, format_tool_error};

    #[test]
    fn path_io_escapes_only_control_characters_and_formats_as_path_io() {
        let cases = [
            ("normal_path", "src/lib.rs", "src/lib.rs"),
            (
                "control_chars_keep_quotes_and_backslashes",
                "dir/\"a\"'b'\\c\nd\re\tf\x1bg",
                r#"dir/"a"'b'\c\nd\re\tf\u{1b}g"#,
            ),
        ];

        for (label, raw_path, expected_path) in cases {
            let err =
                ToolError::path_io(raw_path, io::Error::new(io::ErrorKind::NotFound, "missing"));

            assert_path_io_error_case(label, &err, expected_path, io::ErrorKind::NotFound);
            let rendered = err.to_string();
            assert!(
                !rendered.chars().any(char::is_control),
                "case `{label}`: rendered contains control chars: {rendered:?}"
            );
            assert_eq!(
                rendered,
                format!("I/O error: {expected_path}: missing"),
                "case `{label}`"
            );
            assert_eq!(
                format_tool_error(&err),
                format!("error (path_io): I/O error: {expected_path}: missing"),
                "case `{label}`"
            );
        }
    }

    #[test]
    fn tool_error_io_variants_expose_error_source() {
        let io_err = ToolError::Io(io::Error::new(io::ErrorKind::BrokenPipe, "broken"));
        let path_err = ToolError::path_io(
            "src/lib.rs",
            io::Error::new(io::ErrorKind::NotFound, "missing"),
        );

        assert_eq!(
            io_err.source().map(ToString::to_string).as_deref(),
            Some("broken")
        );
        assert_eq!(
            path_err.source().map(ToString::to_string).as_deref(),
            Some("missing")
        );
    }

    #[test]
    fn format_search_summary_handles_patterns_and_paths() {
        let cases = [
            (
                "pattern_and_path",
                "needle",
                Some("src"),
                Some("needle in src"),
            ),
            ("blank_pattern_with_path", "   ", Some("src"), None),
            ("dot_path", "needle", Some("."), Some("needle")),
            ("dot_slash_path", "needle", Some("./"), Some("needle")),
            ("blank_path", "needle", Some("   "), Some("needle")),
            (
                "padded_dot_path",
                "needle",
                Some(" . "),
                Some("needle in ."),
            ),
        ];

        for (label, pattern, path, expected) in cases {
            assert_eq!(
                format_search_summary(pattern, path).as_deref(),
                expected,
                "case `{label}`"
            );
        }
    }

    #[tokio::test]
    async fn commit_tracked_write_returns_path_io_for_invalid_targets() {
        let dir = tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "not a directory").expect("write blocker");
        let occupied = dir.path().join("occupied");
        fs::create_dir(&occupied).expect("create occupied dir");
        let ctx = ToolContext::new(dir.path());
        let mutation = ctx.file_tracker.lock_mutations().await;

        let cases = [
            (
                "new_beneath_regular_file",
                WriteTarget::New(blocker.join("nested/child.txt")),
                "blocker/nested/child.txt",
                io::ErrorKind::NotADirectory,
            ),
            (
                "existing_directory",
                WriteTarget::Existing(occupied),
                "occupied",
                io::ErrorKind::IsADirectory,
            ),
        ];

        for (label, target, display_path, expected_kind) in cases {
            let err = commit_tracked_write(&ctx, &mutation, target, display_path, "hello".into())
                .await
                .expect_err(label);

            assert_path_io_error_case(label, &err, display_path, expected_kind);
        }
    }

    #[tokio::test]
    async fn commit_tracked_write_new_rejects_existing_file_without_clobbering() {
        let dir = tempdir().expect("tempdir");
        let existing = dir.path().join("existing.txt");
        fs::write(&existing, "original").expect("write existing");
        let ctx = ToolContext::new(dir.path());
        let mutation = ctx.file_tracker.lock_mutations().await;

        let err = commit_tracked_write(
            &ctx,
            &mutation,
            WriteTarget::New(existing.clone()),
            "existing.txt",
            "replacement".into(),
        )
        .await
        .expect_err("existing file must not be clobbered");

        assert!(
            matches!(
                &err,
                ToolError::PreconditionFailed(msg)
                    if msg == "file 'existing.txt' already exists. Read it before modifying it"
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(fs::read_to_string(&existing).expect("read"), "original");
    }

    #[tokio::test]
    async fn bounded_log_writer_write_chunk_if_fits_is_atomic_and_preserves_uncapped_state() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("bounded.log");
        let file = tokio::fs::File::create(&path).await.expect("create log");
        let mut writer = BoundedLogWriter::new(file, 10);

        assert!(!writer.write_chunk(b"123456").await);
        assert!(
            !writer.write_chunk_if_fits("ééé".as_bytes()).await,
            "6-byte UTF-8 footer must not be partially written into 4 remaining bytes"
        );
        assert!(
            !writer.is_capped(),
            "rejected write_chunk_if_fits must not mark writer capped"
        );
        assert!(writer.write_chunk_if_fits(b"7890").await);
        assert!(!writer.is_capped());
        assert!(writer.finish().await);

        assert_eq!(fs::read_to_string(&path).expect("read log"), "1234567890");
    }
}
