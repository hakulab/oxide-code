//! File modification tracking for read-before-edit and external drift detection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use crate::tools::ToolError;

/// Metadata snapshot of a file at the time it was last read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// Last modification timestamp from filesystem metadata.
    pub mtime: SystemTime,
    /// File length in bytes.
    pub len: u64,
}

/// Tracks the last-seen [`FileStamp`] per canonicalized path.
#[derive(Debug, Default)]
pub struct FileTracker {
    stamps: Mutex<HashMap<PathBuf, FileStamp>>,
}

impl FileTracker {
    /// Creates an empty file tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the current `(mtime, len)` stamp for `path` after reading or writing it.
    pub fn record_read(&self, path: &Path) -> Result<FileStamp, ToolError> {
        let canonical = std::fs::canonicalize(path)?;
        let stamp = read_stamp(&canonical)?;
        let mut guard = self.stamps.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(canonical, stamp);
        Ok(stamp)
    }

    /// Verifies that `path` was previously read and has not changed on disk since then.
    pub fn check_unchanged(&self, path: &Path) -> Result<(), ToolError> {
        let canonical = std::fs::canonicalize(path)?;
        let recorded = {
            let guard = self.stamps.lock().unwrap_or_else(PoisonError::into_inner);
            guard.get(&canonical).copied()
        };

        let Some(expected) = recorded else {
            return Err(ToolError::PreconditionFailed(format!(
                "file '{}' must be read before editing",
                path.display()
            )));
        };

        let current = read_stamp(&canonical)?;
        if current != expected {
            return Err(ToolError::PreconditionFailed(format!(
                "file '{}' has been modified since it was last read; read it again before editing",
                path.display()
            )));
        }

        Ok(())
    }
}

fn read_stamp(path: &Path) -> Result<FileStamp, ToolError> {
    let meta = std::fs::metadata(path)?;
    Ok(FileStamp {
        mtime: meta.modified()?,
        len: meta.len(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn check_unchanged_requires_prior_read() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").unwrap();

        let tracker = FileTracker::new();
        let err = tracker.check_unchanged(&file).unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("must be read")));
    }

    #[test]
    fn check_unchanged_passes_after_read_and_detects_external_drift() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").unwrap();

        let tracker = FileTracker::new();
        tracker.record_read(&file).unwrap();
        tracker.check_unchanged(&file).unwrap();

        // External modification changing length guarantees drift even on coarse mtime filesystems.
        fs::write(&file, "hello world!").unwrap();
        let err = tracker.check_unchanged(&file).unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
    }
}
