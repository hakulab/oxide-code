//! File modification tracking for read-before-edit and external drift detection.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use ox_sys::sync::lock_unpoisoned;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

use crate::ToolError;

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
    pub(crate) fn from_metadata(meta: &std::fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.modified()?,
            len: meta.len(),
        })
    }
}

/// Tracks the last-seen [`FileStamp`] per `(session_id, canonical_path)`.
#[derive(Debug, Default)]
pub(crate) struct FileTracker {
    mutation: AsyncMutex<()>,
    stamps: Mutex<HashMap<(Option<String>, PathBuf), FileStamp>>,
}

impl FileTracker {
    /// Creates an empty file tracker.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Serializes file mutations so a competing write cannot invalidate a drift check before its
    /// new stamp is recorded.
    pub(crate) async fn lock_mutations(&self) -> AsyncMutexGuard<'_, ()> {
        self.mutation.lock().await
    }

    /// Records the current stamp after this session reads or writes `path`.
    #[cfg(test)]
    pub(crate) fn record_read(&self, session_id: Option<&str>, path: &Path) -> io::Result<()> {
        let canonical = std::fs::canonicalize(path)?;
        let stamp = read_stamp(&canonical)?;
        self.insert_stamp(session_id, canonical, stamp);
        Ok(())
    }

    /// Stores the stamp captured by this session for `canonical`.
    pub(crate) fn insert_stamp(
        &self,
        session_id: Option<&str>,
        canonical: PathBuf,
        stamp: FileStamp,
    ) {
        let mut guard = lock_unpoisoned(&self.stamps);
        guard.insert((session_id.map(str::to_owned), canonical), stamp);
    }

    /// Returns the canonical target if this session read `path` and it is unchanged, rejecting
    /// dangling symlinks.
    pub(crate) fn check_unchanged(
        &self,
        session_id: Option<&str>,
        path: &Path,
        display_path: &str,
    ) -> Result<PathBuf, ToolError> {
        let canonical = match std::fs::canonicalize(path) {
            Ok(target) => target,
            Err(err) if err.kind() == io::ErrorKind::NotFound && path.is_symlink() => {
                return Err(ToolError::PreconditionFailed(format!(
                    "cannot modify dangling symlink '{display_path}'"
                )));
            }
            Err(err) => return Err(ToolError::path_io(display_path, err)),
        };
        let key = (session_id.map(str::to_owned), canonical);
        let recorded = lock_unpoisoned(&self.stamps).get(&key).copied();
        let (_, canonical) = key;

        let Some(expected) = recorded else {
            return Err(ToolError::PreconditionFailed(format!(
                "file '{display_path}' must be read before editing"
            )));
        };

        let current =
            read_stamp(&canonical).map_err(|err| ToolError::path_io(display_path, err))?;
        if current != expected {
            return Err(ToolError::PreconditionFailed(format!(
                "file '{display_path}' has been modified since it was last read. Read it again before editing"
            )));
        }

        Ok(canonical)
    }
}

fn read_stamp(path: &Path) -> io::Result<FileStamp> {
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
        tracker.record_read(None, &file).expect("record read");
        tracker
            .check_unchanged(None, &file, "sample.txt")
            .expect("unchanged");

        fs::write(&file, "hello world!").expect("external write");
        let err = tracker
            .check_unchanged(None, &file, "sample.txt")
            .expect_err("detect drift");
        assert!(
            matches!(
                &err,
                ToolError::PreconditionFailed(msg)
                    if msg == "file 'sample.txt' has been modified since it was last read. Read it again before editing"
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn check_unchanged_detects_atomic_rename_with_identical_length_new_inode() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").expect("write original");

        let tracker = FileTracker::new();
        let before = read_stamp(&file).expect("read initial stamp");
        tracker.record_read(None, &file).expect("record read");

        let replacement = dir.path().join("replacement.txt");
        fs::write(&replacement, "world").expect("write replacement");
        fs::rename(&replacement, &file).expect("atomic rename");

        let after = read_stamp(&file).expect("read new stamp");
        assert_eq!(before.len, after.len);
        assert_ne!(before.ino, after.ino);

        let err = tracker
            .check_unchanged(None, &file, "sample.txt")
            .expect_err("inode change must fail precondition");
        assert!(
            matches!(
                &err,
                ToolError::PreconditionFailed(msg)
                    if msg == "file 'sample.txt' has been modified since it was last read. Read it again before editing"
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn check_unchanged_requires_prior_read() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").expect("write");

        let tracker = FileTracker::new();
        let err = tracker
            .check_unchanged(None, &file, "sample.txt")
            .expect_err("requires read");
        assert!(
            matches!(
                &err,
                ToolError::PreconditionFailed(msg)
                    if msg == "file 'sample.txt' must be read before editing"
            ),
            "unexpected error: {err:?}"
        );
    }
}
