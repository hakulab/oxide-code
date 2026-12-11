//! Out-of-process core tools (`read`, `write`, `edit`, `bash`) plugin for `oxide-code`.
//!
//! Serves concurrent NDJSON-RPC 2.0 `tool/call` requests over stdio with a shared [`FileTracker`]
//! and `$/cancelRequest` process-group cancellation.

pub mod bash;
pub mod display;
pub mod edit;
pub mod file_tracker;
pub mod read;
pub mod server;
#[cfg(test)]
pub(crate) mod test_support;
pub mod write;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

pub use self::display::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS,
    ToolDisplay, lang_from_path, sanitize_single_line, truncate_display_text,
};
pub use self::file_tracker::{FileStamp, FileTracker};
pub use self::server::serve;

/// Maximum tool output size in bytes before truncation.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Suffix appended when tool output exceeds [`MAX_OUTPUT_BYTES`].
pub(crate) const TRUNCATION_NOTICE: &str = "\n... [output truncated]";

/// Error returned when a tool cannot be resolved or executed.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Tool arguments failed deserialization or validation.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    /// Underlying filesystem or process I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A tool precondition failed (for example, read-before-edit or ambiguous match).
    #[error("{0}")]
    PreconditionFailed(String),
}

/// Output produced by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolOutput {
    /// Textual output returned to the model.
    pub content: String,
    /// Whether the tool invocation resulted in an error.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Optional structured presentation payload for UI hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolDisplay>,
}

impl ToolOutput {
    /// Creates a successful tool output.
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            display: None,
        }
    }

    /// Creates an error tool output.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            display: None,
        }
    }

    /// Attaches a structured [`ToolDisplay`] payload to this tool output.
    #[must_use]
    pub fn with_display(mut self, display: ToolDisplay) -> Self {
        self.display = Some(display);
        self
    }
}

/// Shared execution context passed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory used to resolve relative paths and run commands.
    pub cwd: PathBuf,
    /// Shared tracker enforcing read-before-edit and external drift detection.
    pub file_tracker: Arc<FileTracker>,
    /// Cancellation token observed by long-running tools such as `bash`.
    pub cancel: CancellationToken,
}

impl ToolContext {
    /// Creates a new tool context rooted at `cwd` with a fresh [`FileTracker`].
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            file_tracker: Arc::new(FileTracker::new()),
            cancel: CancellationToken::new(),
        }
    }

    /// Returns a copy of this context bound to `cancel`.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Resolves `path` against `self.cwd` when relative, or returns it as-is when absolute.
    pub fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }
}

/// Acquires `mutex`, recovering the inner guard if a previous holder panicked.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Validates that `path` is non-empty and resolves it against `ctx.cwd`.
pub(crate) fn resolve_non_empty_path(ctx: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    if path.trim().is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".into()));
    }
    Ok(ctx.resolve_path(path))
}

/// Atomically writes `content` to `write_path` on a blocking thread and records the updated
/// metadata stamp for `tracked_path` in `ctx.file_tracker`.
pub(crate) async fn commit_tracked_write(
    ctx: &ToolContext,
    tracked_path: &Path,
    write_path: PathBuf,
    content: String,
) -> Result<(), ToolError> {
    tokio::task::spawn_blocking(move || ox_sys::fs::atomic_write(&write_path, content))
        .await
        .map_err(|err| ToolError::Io(io::Error::other(err)))??;
    ctx.file_tracker.record_read(tracked_path)?;
    Ok(())
}
