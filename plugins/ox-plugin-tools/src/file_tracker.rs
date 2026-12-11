//! File modification tracking for read-before-edit and external drift detection.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use crate::ToolError;

/// Metadata snapshot of a file at the time it was last read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// Device ID containing the file.
    pub dev: u64,
    /// Inode number of the file.
    pub ino: u64,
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

    /// Records the current `(dev, ino, mtime, len)` stamp for `path` after reading or writing it.
    pub fn record_read(&self, path: &Path) -> Result<FileStamp, ToolError> {
        let canonical = std::fs::canonicalize(path)?;
        let stamp = read_stamp(&canonical)?;
        let mut guard = lock_unpoisoned(&self.stamps);
        guard.insert(canonical, stamp);
        Ok(stamp)
    }

    /// Verifies that `path` was previously read and has not changed on disk since then.
    pub fn check_unchanged(&self, path: &Path) -> Result<(), ToolError> {
        let canonical = std::fs::canonicalize(path)?;
        let recorded = {
            let guard = lock_unpoisoned(&self.stamps);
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
                "file '{}' has been modified since it was last read. Read it again before editing",
                path.display()
            )));
        }

        Ok(())
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_stamp(path: &Path) -> Result<FileStamp, ToolError> {
    let meta = std::fs::metadata(path)?;
    Ok(FileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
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
    fn check_unchanged_passes_after_read_and_detects_external_drift() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").expect("write");

        let tracker = FileTracker::new();
        tracker.record_read(&file).expect("record read");
        tracker.check_unchanged(&file).expect("unchanged");

        fs::write(&file, "hello world!").expect("external write");
        let err = tracker.check_unchanged(&file).expect_err("detect drift");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
    }

    #[test]
    fn check_unchanged_detects_atomic_rename_with_identical_length_new_inode() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").expect("write original");

        let tracker = FileTracker::new();
        let before = tracker.record_read(&file).expect("record read");

        let replacement = dir.path().join("replacement.txt");
        fs::write(&replacement, "world").expect("write replacement");
        fs::rename(&replacement, &file).expect("atomic rename");

        let after = read_stamp(&file).expect("read new stamp");
        assert_eq!(before.len, after.len);
        assert_ne!(before.ino, after.ino);

        let err = tracker
            .check_unchanged(&file)
            .expect_err("inode change must fail precondition");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
    }

    #[test]
    fn check_unchanged_requires_prior_read() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").expect("write");

        let tracker = FileTracker::new();
        let err = tracker.check_unchanged(&file).expect_err("requires read");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("must be read")));
    }
}
