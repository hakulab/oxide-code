//! File-locked, owner-only (`0600`) persistent OpenAI OAuth token store.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ox_sys::fs::{
    acquire_private_lock_until, atomic_write_private, ensure_private_parent_dir, lock_path_for,
    read_optional,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_STORE_VERSION: u32 = 1;

/// Errors returned while reading, writing, or locking the OpenAI OAuth token store.
#[derive(Debug, Error)]
pub(crate) enum TokenStoreError {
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

/// Persisted OpenAI OAuth token bundle for a single account slot.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredToken {
    /// OAuth bearer access token.
    pub(crate) access_token: String,
    /// Optional rotating refresh token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) refresh_token: Option<String>,
    /// Optional OIDC ID token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id_token: Option<String>,
    /// Unix epoch timestamp in seconds when `access_token` expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<i64>,
    /// Observed lifetime in seconds when `access_token` was issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ttl_secs: Option<u64>,
    /// `ChatGPT` account identifier sent via `ChatGPT-Account-Id`.
    pub(crate) account_id: String,
    /// Optional account email address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) email: Option<String>,
    /// Optional `ChatGPT` plan type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) plan_type: Option<String>,
    /// OAuth issuer URL used when obtaining this token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) issuer: Option<String>,
    /// OAuth client identifier used when obtaining this token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_id: Option<String>,
}

impl fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredToken")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("expires_at", &self.expires_at)
            .field("ttl_secs", &self.ttl_secs)
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("plan_type", &self.plan_type)
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .finish()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct TokenStoreFile {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    accounts: BTreeMap<String, StoredToken>,
}

const fn default_store_version() -> u32 {
    TOKEN_STORE_VERSION
}

/// Exclusive lock guard permitting serialized read-modify-write operations on [`TokenStore`].
pub(crate) struct TokenStoreGuard {
    path: PathBuf,
    _lock_file: File,
}

impl TokenStoreGuard {
    /// Reads the latest token entry for `key` directly from disk.
    pub(crate) fn get(&self, key: &str) -> Result<Option<StoredToken>, TokenStoreError> {
        let store = read_store_file(&self.path)?;
        Ok(store.accounts.get(key).cloned())
    }

    /// Inserts or updates `key` with `token` and persists atomically with mode `0600`.
    pub(crate) fn set(&self, key: String, token: StoredToken) -> Result<(), TokenStoreError> {
        let mut store = read_store_file(&self.path)?;
        store.version = TOKEN_STORE_VERSION;
        _ = store.accounts.insert(key, token);
        write_store_file(&self.path, &store)
    }

    /// Removes `key` if present and persists atomically with mode `0600`.
    pub(crate) fn remove(&self, key: &str) -> Result<bool, TokenStoreError> {
        let mut store = read_store_file(&self.path)?;
        let removed = store.accounts.remove(key).is_some();
        if removed {
            write_store_file(&self.path, &store)?;
        }
        Ok(removed)
    }
}

/// File-backed OpenAI OAuth token store synchronized across processes via a sibling `.lock` file.
#[derive(Debug, Clone)]
pub(crate) struct TokenStore {
    path: PathBuf,
    lock_timeout: Duration,
}

impl TokenStore {
    /// Creates a token store backed by `path`.
    pub(crate) const fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
        }
    }

    /// Overrides the maximum duration to wait when acquiring the exclusive `.lock` file.
    #[cfg(test)]
    pub(crate) const fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// Acquires an exclusive cross-process OS lock on `<path>.lock` and returns a lock guard.
    ///
    /// Acquires the blocking OS lock inside `spawn_blocking` so Tokio worker threads are never
    /// blocked on file-lock contention, and exits the blocking wait cleanly when `cancel` is
    /// triggered.
    pub(crate) async fn lock(
        &self,
        cancel: &CancellationToken,
    ) -> Result<TokenStoreGuard, TokenStoreError> {
        if cancel.is_cancelled() {
            return Err(TokenStoreError::Cancelled);
        }

        let path = self.path.clone();
        let lock_path = lock_path_for(&self.path);
        let timeout = self.lock_timeout;
        let lock_cancel = cancel.clone();

        let lock_file = tokio::task::spawn_blocking(move || {
            ensure_private_parent_dir(&path).map_err(|source| TokenStoreError::Io {
                path: path.clone(),
                source,
            })?;
            acquire_exclusive_lock(&lock_path, timeout, &lock_cancel)
        })
        .await
        .map_err(|err| TokenStoreError::Io {
            path: self.path.clone(),
            source: std::io::Error::other(err.to_string()),
        })??;

        Ok(TokenStoreGuard {
            path: self.path.clone(),
            _lock_file: lock_file,
        })
    }

    /// Reads the stored token for `key` directly from disk without acquiring the `.lock` file.
    ///
    /// Safe because [`write_store_file`] updates the file via atomic temp-file rename, so
    /// unlocked readers always observe a complete snapshot.
    pub(crate) fn read_unlocked(&self, key: &str) -> Result<Option<StoredToken>, TokenStoreError> {
        let store = read_store_file(&self.path)?;
        Ok(store.accounts.get(key).cloned())
    }

    /// Loads the stored token for `key` under an exclusive lock.
    pub(crate) async fn load(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<StoredToken>, TokenStoreError> {
        let guard = self.lock(cancel).await?;
        guard.get(key)
    }

    /// Persists `token` under `key` with an exclusive lock and atomic `0600` write.
    pub(crate) async fn save(
        &self,
        key: &str,
        token: StoredToken,
        cancel: &CancellationToken,
    ) -> Result<(), TokenStoreError> {
        let guard = self.lock(cancel).await?;
        guard.set(key.to_owned(), token)
    }

    /// Removes any stored token for `key` under an exclusive lock.
    pub(crate) async fn delete(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, TokenStoreError> {
        let guard = self.lock(cancel).await?;
        guard.remove(key)
    }
}

fn acquire_exclusive_lock(
    lock_path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<File, TokenStoreError> {
    acquire_private_lock_until(lock_path, timeout, || cancel.is_cancelled()).map_err(|source| {
        match source.kind() {
            ErrorKind::Interrupted if cancel.is_cancelled() => TokenStoreError::Cancelled,
            ErrorKind::TimedOut => TokenStoreError::LockTimeout {
                path: lock_path.to_path_buf(),
            },
            _ => TokenStoreError::Io {
                path: lock_path.to_path_buf(),
                source,
            },
        }
    })
}

fn read_store_file(path: &Path) -> Result<TokenStoreFile, TokenStoreError> {
    let Some(raw) = read_optional(path).map_err(|source| TokenStoreError::Io {
        path: path.to_path_buf(),
        source,
    })?
    else {
        return Ok(TokenStoreFile {
            version: TOKEN_STORE_VERSION,
            accounts: BTreeMap::new(),
        });
    };
    if raw.trim().is_empty() {
        return Ok(TokenStoreFile {
            version: TOKEN_STORE_VERSION,
            accounts: BTreeMap::new(),
        });
    }
    serde_json::from_str(&raw).map_err(|err| TokenStoreError::Json(err.to_string()))
}

fn write_store_file(path: &Path, store: &TokenStoreFile) -> Result<(), TokenStoreError> {
    let json = serde_json::to_string_pretty(store)
        .map_err(|err| TokenStoreError::Json(err.to_string()))?;
    atomic_write_private(path, json).map_err(|source| TokenStoreError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{StoredToken, TokenStore, TokenStoreError};

    fn sample_token() -> StoredToken {
        StoredToken {
            access_token: "secret-access-token-xyz".to_owned(),
            refresh_token: Some("secret-refresh-token-abc".to_owned()),
            id_token: Some("secret-id-token-def".to_owned()),
            expires_at: Some(1_900_000_000),
            ttl_secs: Some(3600),
            account_id: "acct_test".to_owned(),
            email: Some("dev@example.com".to_owned()),
            plan_type: Some("pro".to_owned()),
            issuer: Some("https://auth.openai.com".to_owned()),
            client_id: Some("app_test".to_owned()),
        }
    }

    #[tokio::test]
    async fn save_sets_0600_permissions_and_roundtrips() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("nested").join("openai-auth.json");
        let store = TokenStore::new(path.clone());
        let token = sample_token();

        let cancel = CancellationToken::new();
        store
            .save("default", token.clone(), &cancel)
            .await
            .expect("save");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token store file must have 0600 permissions");

        let loaded = store.load("default", &cancel).await.expect("load");
        assert_eq!(loaded, Some(token));

        assert!(store.delete("default", &cancel).await.expect("delete"));
        assert_eq!(
            store
                .load("default", &cancel)
                .await
                .expect("load after delete"),
            None
        );
    }

    #[tokio::test]
    async fn read_unlocked_handles_missing_entries_and_reads_while_lock_held() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(path);
        let token = sample_token();
        let cancel = CancellationToken::new();

        assert_eq!(store.read_unlocked("default").expect("missing file"), None);

        store
            .save("default", token.clone(), &cancel)
            .await
            .expect("save");
        assert_eq!(store.read_unlocked("other").expect("missing key"), None);

        let _guard = store
            .lock(&CancellationToken::new())
            .await
            .expect("exclusive lock");
        assert_eq!(
            store
                .read_unlocked("default")
                .expect("unlocked read while locked"),
            Some(token)
        );
    }

    #[tokio::test]
    async fn lock_honors_cancellation_and_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(path).with_lock_timeout(Duration::from_millis(80));

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = store
            .lock(&pre_cancelled)
            .await
            .err()
            .expect("pre-cancelled lock must fail");
        assert!(matches!(err, TokenStoreError::Cancelled));

        let _held = store
            .lock(&CancellationToken::new())
            .await
            .expect("initial lock");

        let timeout_err = store
            .lock(&CancellationToken::new())
            .await
            .err()
            .expect("contended lock must time out");
        assert!(matches!(timeout_err, TokenStoreError::LockTimeout { .. }));

        let cancel = CancellationToken::new();
        let cancel_contender = cancel.clone();
        let slow_store = store.clone().with_lock_timeout(Duration::from_secs(5));
        let contender = tokio::spawn(async move { slow_store.lock(&cancel_contender).await });

        tokio::task::yield_now().await;
        cancel.cancel();

        let err = tokio::time::timeout(Duration::from_secs(2), contender)
            .await
            .expect("cancelled lock wait timed out")
            .expect("join contender")
            .err()
            .expect("cancelled lock wait must fail");
        assert!(matches!(err, TokenStoreError::Cancelled));
    }

    #[test]
    fn stored_token_debug_redacts_secrets() {
        let token = sample_token();
        let debug = format!("{token:?}");
        assert!(!debug.contains("secret-access-token-xyz"));
        assert!(!debug.contains("secret-refresh-token-abc"));
        assert!(!debug.contains("secret-id-token-def"));
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("acct_test"));
    }
}
