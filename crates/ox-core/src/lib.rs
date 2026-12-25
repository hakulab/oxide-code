//! Wire-neutral core types, configuration, and streaming LLM clients for `oxide-code`.

pub mod agent;
pub mod attachments;
pub mod catalog;
pub mod client;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context;
pub mod diagnostics;
pub mod doctor;
pub mod elicitation;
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

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

pub use ox_protocol::budget;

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

/// Waits for `cancel` to be triggered, or pends forever when no token is provided.
pub(crate) async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Sleeps for `duration` and returns it, or pends forever when no duration is provided.
pub(crate) async fn sleep_or_pending(duration: Option<Duration>) -> Duration {
    match duration {
        Some(duration) => {
            tokio::time::sleep(duration).await;
            duration
        }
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
