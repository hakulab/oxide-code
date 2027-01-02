//! File-locked, owner-only (`0600`) persistent JSON map store for OAuth credentials.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ox_sys::fs::{
    acquire_private_lock_until, atomic_write_private, ensure_private_parent_dir, lock_path_for,
    read_optional,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Default maximum time to wait when acquiring the sibling `.lock` file.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

const STORE_VERSION: u32 = 1;

/// Errors returned while reading, writing, or locking a [`LockedJsonMapStore`].
#[derive(Debug, Error)]
pub enum StoreError {
    /// Waiting for the exclusive lock file was cancelled.
    #[error("token store lock acquisition cancelled")]
    Cancelled,
    /// Timed out waiting for the exclusive lock file.
    #[error("timed out waiting for token store lock `{}`", path.display())]
    LockTimeout {
        /// Lock file path.
        path: PathBuf,
    },
    /// Underlying filesystem I/O failure.
    #[error("token store I/O error at `{}`: {source}", path.display())]
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse or serialize the token store JSON payload.
    #[error("token store JSON error: {0}")]
    Json(String),
}

/// Exclusive lock guard permitting serialized read-modify-write operations on
/// [`LockedJsonMapStore`].
pub struct LockedJsonMapGuard<T> {
    path: PathBuf,
    map_field: &'static str,
    _lock_file: File,
    _marker: PhantomData<fn() -> T>,
}

impl<T> LockedJsonMapGuard<T> {
    /// Reads the latest entry for `key` directly from disk.
    pub fn get(&self, key: &str) -> Result<Option<T>, StoreError>
    where
        T: DeserializeOwned,
    {
        let mut entries = read_store_map::<T>(&self.path, self.map_field)?;
        Ok(entries.remove(key))
    }

    /// Inserts or updates `key` with `value` and persists atomically with mode `0600`.
    pub fn set(&self, key: String, value: T) -> Result<(), StoreError>
    where
        T: Serialize + DeserializeOwned,
    {
        let mut entries = read_store_map::<T>(&self.path, self.map_field)?;
        _ = entries.insert(key, value);
        write_store_map(&self.path, self.map_field, &entries)
    }

    /// Removes `key` if present and persists atomically with mode `0600`.
    pub fn remove(&self, key: &str) -> Result<bool, StoreError>
    where
        T: Serialize + DeserializeOwned,
    {
        let mut entries = read_store_map::<T>(&self.path, self.map_field)?;
        let removed = entries.remove(key).is_some();
        if removed {
            write_store_map(&self.path, self.map_field, &entries)?;
        }
        Ok(removed)
    }
}

/// File-backed JSON map store synchronized across processes via a sibling `.lock` file.
///
/// Persists entries under `{"version": 1, "<map_field>": { ... }}` with `0700` parent directories
/// and atomic `0600` file writes.
#[derive(Debug)]
pub struct LockedJsonMapStore<T> {
    path: PathBuf,
    map_field: &'static str,
    lock_timeout: Duration,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for LockedJsonMapStore<T> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            map_field: self.map_field,
            lock_timeout: self.lock_timeout,
            _marker: PhantomData,
        }
    }
}

impl<T> LockedJsonMapStore<T> {
    /// Creates a store backed by `path` whose top-level JSON map is stored under `map_field`.
    pub const fn new(path: PathBuf, map_field: &'static str) -> Self {
        Self {
            path,
            map_field,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            _marker: PhantomData,
        }
    }

    /// Overrides the maximum duration to wait when acquiring the exclusive `.lock` file.
    #[cfg(test)]
    #[must_use]
    const fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// Acquires an exclusive cross-process OS lock on `<path>.lock` and returns a lock guard.
    ///
    /// Runs the blocking OS lock wait inside `spawn_blocking` so Tokio worker threads are never
    /// blocked on file-lock contention, and exits cleanly when `cancel` is triggered or the
    /// returned future is dropped.
    pub async fn lock(
        &self,
        cancel: &CancellationToken,
    ) -> Result<LockedJsonMapGuard<T>, StoreError> {
        if cancel.is_cancelled() {
            return Err(StoreError::Cancelled);
        }

        let path = self.path.clone();
        let lock_path = lock_path_for(&self.path);
        let timeout = self.lock_timeout;
        let local_cancel = cancel.child_token();
        let _cancel_guard = LockCancelGuard(local_cancel.clone());

        let lock_file = tokio::task::spawn_blocking(move || {
            ensure_private_parent_dir(&path).map_err(|source| StoreError::Io {
                path: path.clone(),
                source,
            })?;
            acquire_exclusive_lock(&lock_path, timeout, &local_cancel)
        })
        .await
        .map_err(|err| StoreError::Io {
            path: self.path.clone(),
            source: std::io::Error::other(err.to_string()),
        })??;

        Ok(LockedJsonMapGuard {
            path: self.path.clone(),
            map_field: self.map_field,
            _lock_file: lock_file,
            _marker: PhantomData,
        })
    }

    /// Reads the stored entry for `key` directly from disk without acquiring the `.lock` file.
    ///
    /// Safe because writes use atomic temp-file rename, so unlocked readers always observe a
    /// complete snapshot.
    pub fn read_unlocked(&self, key: &str) -> Result<Option<T>, StoreError>
    where
        T: DeserializeOwned,
    {
        let mut entries = read_store_map::<T>(&self.path, self.map_field)?;
        Ok(entries.remove(key))
    }

    /// Loads the stored entry for `key` under an exclusive lock.
    pub async fn load(&self, key: &str, cancel: &CancellationToken) -> Result<Option<T>, StoreError>
    where
        T: DeserializeOwned,
    {
        let guard = self.lock(cancel).await?;
        guard.get(key)
    }

    /// Persists `value` under `key` with an exclusive lock and atomic `0600` write.
    pub async fn save(
        &self,
        key: &str,
        value: T,
        cancel: &CancellationToken,
    ) -> Result<(), StoreError>
    where
        T: Serialize + DeserializeOwned,
    {
        let guard = self.lock(cancel).await?;
        guard.set(key.to_owned(), value)
    }

    /// Removes any stored entry for `key` under an exclusive lock.
    pub async fn delete(&self, key: &str, cancel: &CancellationToken) -> Result<bool, StoreError>
    where
        T: Serialize + DeserializeOwned,
    {
        let guard = self.lock(cancel).await?;
        guard.remove(key)
    }
}

struct LockCancelGuard(CancellationToken);

impl Drop for LockCancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn acquire_exclusive_lock(
    lock_path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<File, StoreError> {
    acquire_private_lock_until(lock_path, timeout, || cancel.is_cancelled()).map_err(|source| {
        match source.kind() {
            ErrorKind::Interrupted if cancel.is_cancelled() => StoreError::Cancelled,
            ErrorKind::TimedOut => StoreError::LockTimeout {
                path: lock_path.to_path_buf(),
            },
            _ => StoreError::Io {
                path: lock_path.to_path_buf(),
                source,
            },
        }
    })
}

fn read_store_map<T: DeserializeOwned>(
    path: &Path,
    map_field: &str,
) -> Result<BTreeMap<String, T>, StoreError> {
    let Some(raw) = read_optional(path).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })?
    else {
        return Ok(BTreeMap::new());
    };
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut root: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&raw).map_err(|err| StoreError::Json(err.to_string()))?;
    if let Some(version) = root.remove("version") {
        let parsed_version: u32 =
            serde_json::from_value(version).map_err(|err| StoreError::Json(err.to_string()))?;
        if parsed_version != STORE_VERSION {
            return Err(StoreError::Json(format!(
                "unsupported token store version {parsed_version} (expected {STORE_VERSION})"
            )));
        }
    }
    match root.remove(map_field) {
        Some(value) => serde_json::from_value::<BTreeMap<String, T>>(value)
            .map_err(|err| StoreError::Json(err.to_string())),
        None => Ok(BTreeMap::new()),
    }
}

fn write_store_map<T: Serialize>(
    path: &Path,
    map_field: &str,
    entries: &BTreeMap<String, T>,
) -> Result<(), StoreError> {
    let mut root = serde_json::Map::with_capacity(2);
    _ = root.insert("version".to_owned(), serde_json::Value::from(STORE_VERSION));
    let entries_value =
        serde_json::to_value(entries).map_err(|err| StoreError::Json(err.to_string()))?;
    _ = root.insert(map_field.to_owned(), entries_value);
    let json = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|err| StoreError::Json(err.to_string()))?;
    atomic_write_private(path, json).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{LockedJsonMapStore, StoreError};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleEntry {
        access_token: String,
    }

    #[tokio::test]
    async fn save_roundtrips_with_0700_dir_0600_files_and_exact_schema() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("nested").join("tokens.json");
        let store: LockedJsonMapStore<SampleEntry> =
            LockedJsonMapStore::new(path.clone(), "tokens");
        let cancel = CancellationToken::new();
        let entry = SampleEntry {
            access_token: "tok-1".to_owned(),
        };
        let other = SampleEntry {
            access_token: "tok-2".to_owned(),
        };

        assert_eq!(store.load("k", &cancel).await.expect("load empty"), None);
        store
            .save("k", entry.clone(), &cancel)
            .await
            .expect("save entry");
        store
            .save("other", other.clone(), &cancel)
            .await
            .expect("save second entry");

        let dir_mode = fs::metadata(dir.path().join("nested"))
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&path).expect("file meta").permissions().mode() & 0o777;
        let lock_mode = fs::metadata(dir.path().join("nested").join("tokens.json.lock"))
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        assert_eq!(lock_mode, 0o600);

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read json"))
                .expect("parse json");
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["tokens"]["k"]["access_token"], "tok-1");
        assert_eq!(raw["tokens"]["other"]["access_token"], "tok-2");

        assert_eq!(store.load("k", &cancel).await.expect("load"), Some(entry));
        assert!(store.delete("k", &cancel).await.expect("delete existing"));
        assert!(!store.delete("k", &cancel).await.expect("delete missing"));
        assert_eq!(
            store.load("k", &cancel).await.expect("load after delete"),
            None
        );
        assert_eq!(
            store
                .load("other", &cancel)
                .await
                .expect("second key survives delete"),
            Some(other)
        );
    }

    #[tokio::test]
    async fn handles_whitespace_versionless_and_corrupt_files() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("accounts.json");
        let store: LockedJsonMapStore<SampleEntry> =
            LockedJsonMapStore::new(path.clone(), "accounts");
        let cancel = CancellationToken::new();

        fs::write(&path, "   \n\t ").expect("write whitespace");
        assert_eq!(
            store.load("k", &cancel).await.expect("load whitespace"),
            None
        );

        fs::write(&path, r#"{"accounts":{"k":{"access_token":"v0"}}}"#).expect("write versionless");
        assert_eq!(
            store
                .load("k", &cancel)
                .await
                .expect("load versionless")
                .expect("entry")
                .access_token,
            "v0"
        );

        fs::write(
            &path,
            r#"{"version":2,"accounts":{"k":{"access_token":"v2"}}}"#,
        )
        .expect("write unsupported version");
        let version_err = store
            .load("k", &cancel)
            .await
            .expect_err("unsupported store version must fail");
        assert!(matches!(version_err, StoreError::Json(_)));

        fs::write(&path, "{not-valid-json").expect("write corrupt");
        let err = store
            .load("k", &cancel)
            .await
            .expect_err("corrupt json must fail");
        assert!(matches!(err, StoreError::Json(_)));
    }

    #[tokio::test]
    async fn read_unlocked_handles_missing_entries_and_reads_while_locked() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("accounts.json");
        let store: LockedJsonMapStore<SampleEntry> = LockedJsonMapStore::new(path, "accounts");
        let cancel = CancellationToken::new();
        let entry = SampleEntry {
            access_token: "tok-unlocked".to_owned(),
        };

        assert_eq!(store.read_unlocked("default").expect("missing file"), None);
        store
            .save("default", entry.clone(), &cancel)
            .await
            .expect("save");
        assert_eq!(store.read_unlocked("other").expect("missing key"), None);

        let _guard = store.lock(&cancel).await.expect("exclusive lock");
        assert_eq!(
            store
                .read_unlocked("default")
                .expect("unlocked read while locked"),
            Some(entry)
        );
    }

    #[tokio::test]
    async fn lock_honors_timeout_and_cancellation() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("tokens.json");
        let store: LockedJsonMapStore<SampleEntry> =
            LockedJsonMapStore::new(path, "tokens").with_lock_timeout(Duration::from_millis(80));

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = store
            .lock(&pre_cancelled)
            .await
            .err()
            .expect("pre-cancelled lock must fail");
        assert!(matches!(err, StoreError::Cancelled));

        let _held = store
            .lock(&CancellationToken::new())
            .await
            .expect("initial lock");

        let timeout_err = store
            .lock(&CancellationToken::new())
            .await
            .err()
            .expect("contended lock must time out");
        assert!(matches!(timeout_err, StoreError::LockTimeout { .. }));

        let cancel = CancellationToken::new();
        let cancel_contender = cancel.clone();
        let slow_store = store.clone().with_lock_timeout(Duration::from_secs(5));
        let contender = tokio::spawn(async move { slow_store.lock(&cancel_contender).await });

        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();

        let err = tokio::time::timeout(Duration::from_secs(2), contender)
            .await
            .expect("cancelled lock wait timed out")
            .expect("join contender")
            .err()
            .expect("cancelled lock wait must fail");
        assert!(matches!(err, StoreError::Cancelled));
    }

    #[test]
    fn dropping_lock_future_unblocks_blocking_wait_promptly() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("tokens.json");
        let store: LockedJsonMapStore<SampleEntry> =
            LockedJsonMapStore::new(path, "tokens").with_lock_timeout(Duration::from_secs(30));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        let cancel = CancellationToken::new();

        let _held = rt.block_on(async {
            let held = store
                .lock(&CancellationToken::new())
                .await
                .expect("initial lock");

            let lock_fut = store.lock(&cancel);
            tokio::pin!(lock_fut);
            tokio::select! {
                res = &mut lock_fut => {
                    let err = res.err();
                    panic!("contended lock should not succeed: {err:?}");
                }
                () = tokio::time::sleep(Duration::from_millis(30)) => {}
            }

            held
        });

        assert!(
            !cancel.is_cancelled(),
            "dropping lock future must not cancel parent token"
        );
        let started = std::time::Instant::now();
        rt.shutdown_timeout(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "blocking lock wait should exit promptly on future drop"
        );
    }
}
