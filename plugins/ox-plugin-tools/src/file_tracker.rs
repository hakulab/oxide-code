//! File modification tracking for read-before-edit and external drift detection.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::{ToolError, lock_unpoisoned};

/// Metadata snapshot of a file at the time it was last read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    mtime: SystemTime,
    len: u64,
}

impl FileStamp {
    /// Captures a [`FileStamp`] from already-fetched file metadata.
    pub(crate) fn from_metadata(meta: &std::fs::Metadata) -> Result<Self, ToolError> {
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.modified()?,
            len: meta.len(),
        })
    }
}

/// Tracks the last-seen [`FileStamp`] per canonicalized path.
#[derive(Debug, Default)]
pub(crate) struct FileTracker {
    stamps: Mutex<HashMap<PathBuf, FileStamp>>,
}

impl FileTracker {
    /// Creates an empty file tracker.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records the current `(dev, ino, mtime, len)` stamp for `path` after reading or writing it.
    pub(crate) fn record_read(&self, path: &Path) -> Result<(), ToolError> {
        let canonical = std::fs::canonicalize(path)?;
        let stamp = read_stamp(&canonical)?;
        self.insert_stamp(canonical, stamp);
        Ok(())
    }

    /// Stores a previously captured [`FileStamp`] for `canonical`.
    pub(crate) fn insert_stamp(&self, canonical: PathBuf, stamp: FileStamp) {
        let mut guard = lock_unpoisoned(&self.stamps);
        guard.insert(canonical, stamp);
    }

    /// Verifies that `path` was previously read and has not changed on disk since then.
    pub(crate) fn check_unchanged(&self, path: &Path) -> Result<(), ToolError> {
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

fn read_stamp(path: &Path) -> Result<FileStamp, ToolError> {
    let meta = std::fs::metadata(path)?;
    FileStamp::from_metadata(&meta)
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
        let before = read_stamp(&file).expect("read initial stamp");
        tracker.record_read(&file).expect("record read");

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
