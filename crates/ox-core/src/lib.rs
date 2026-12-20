//! Wire-neutral core types, configuration, and streaming LLM clients for `oxide-code`.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use tokio_util::sync::CancellationToken;

pub mod agent;
pub mod attachments;
pub mod budget;
pub mod catalog;
pub mod client;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context;
pub mod diagnostics;
pub mod doctor;
pub mod frontmatter;
pub mod hooks;
pub mod mailbox;
pub mod message;
pub mod permissions;
pub mod plugin;
pub mod prompt;
pub mod retry;
pub mod session;
pub mod skills;
pub mod sqlite;
pub mod subagent;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tools;
pub mod trust;

/// Error message emitted when a tool call or turn is cancelled by a user interrupt.
pub const CANCELLED_BY_USER_MESSAGE: &str = "Cancelled by user interrupt";

pub(crate) fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// Acquires `mutex`, recovering the inner value if a previous holder panicked.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Acquires a shared read guard on `lock`, recovering the inner value if a previous writer panicked.
pub(crate) fn read_unpoisoned<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

/// Acquires an exclusive write guard on `lock`, recovering the inner value if a previous writer
/// panicked.
pub(crate) fn write_unpoisoned<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

/// Waits for `cancel` to be triggered, or pends forever when no token is provided.
pub(crate) async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Opens `path` non-blockingly, verifies it is a regular file, and reads its UTF-8 contents.
///
/// Rejects non-regular files such as FIFOs, directories, or device nodes with
/// [`io::ErrorKind::InvalidInput`] without blocking on `open`.
pub(crate) fn read_regular_to_string(path: &Path) -> io::Result<String> {
    let Some(mut file) = ox_sys::fs::open_regular_nonblocking(path)? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    };
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

/// Canonicalizes `path` when present, returning `Ok(None)` when absent and propagating errors
/// (including `NotFound` for dangling symlinks).
pub(crate) fn canonicalize_if_present(path: &Path) -> io::Result<Option<PathBuf>> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                Err(err)
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(err),
    }
}
