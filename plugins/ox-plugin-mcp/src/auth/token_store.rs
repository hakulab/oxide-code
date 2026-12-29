//! File-locked, owner-only (`0600`) persistent OAuth token store.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, TryLockError};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ox_sys::fs::{
    atomic_write_private, ensure_private_parent_dir, lock_path_for, open_private_lock_file,
    read_optional,
};
use ox_sys::xdg;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Environment variable overriding the default token store file path (primarily for tests).
pub(crate) const TOKEN_STORE_PATH_ENV: &str = "OX_MCP_TOKEN_STORE";

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TOKEN_STORE_VERSION: u32 = 1;

/// Errors returned while reading, writing, or locking the OAuth token store.
#[derive(Debug, Error)]
pub(crate) enum TokenStoreError {
    /// Could not determine a state directory for persisting tokens.
    #[error("unable to determine XDG state directory for OAuth token store")]
    NoStateDir,
    /// Waiting for the exclusive lock file was cancelled.
    #[error("OAuth token store lock acquisition cancelled")]
    Cancelled,
    /// Timed out waiting for the exclusive lock file.
    #[error("timed out waiting for OAuth token store lock `{}`", path.display())]
    LockTimeout {
        /// Lock file path.
        path: PathBuf,
    },
    /// Underlying filesystem I/O failure.
    #[error("OAuth token store I/O error at `{}`: {source}", path.display())]
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse or serialize the token store JSON payload.
    #[error("OAuth token store JSON error: {0}")]
    Json(String),
}

/// Persisted OAuth token bundle for a single MCP server and client identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredToken {
    /// Bearer access token.
    pub(crate) access_token: String,
    /// Optional refresh token for silent renewal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) refresh_token: Option<String>,
    /// Unix epoch timestamp in seconds when `access_token` expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<i64>,
    /// Observed lifetime in seconds when `access_token` was issued, used to compute the proactive
    /// refresh window `min(60s, ttl / 2)` consistently across processes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ttl_secs: Option<u64>,
    /// Client identifier used to issue this token (including dynamically registered clients).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_id: Option<String>,
    /// Optional client secret issued during dynamic client registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_secret: Option<String>,
    /// Authorization server token endpoint used for silent refresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token_endpoint: Option<String>,
    /// Granted scopes, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scopes: Option<Vec<String>>,
}

impl fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredToken")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("ttl_secs", &self.ttl_secs)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_endpoint", &self.token_endpoint)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct TokenStoreFile {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    tokens: BTreeMap<String, StoredToken>,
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
        Ok(store.tokens.get(key).cloned())
    }

    /// Inserts or updates `key` with `token` and persists atomically with mode `0600`.
    pub(crate) fn set(&self, key: String, token: StoredToken) -> Result<(), TokenStoreError> {
        let mut store = read_store_file(&self.path)?;
        store.version = TOKEN_STORE_VERSION;
        store.tokens.insert(key, token);
        write_store_file(&self.path, &store)
    }

    /// Removes `key` if present and persists atomically with mode `0600`.
    pub(crate) fn remove(&self, key: &str) -> Result<bool, TokenStoreError> {
        let mut store = read_store_file(&self.path)?;
        let removed = store.tokens.remove(key).is_some();
        if removed {
            write_store_file(&self.path, &store)?;
        }
        Ok(removed)
    }
}

/// File-backed OAuth token store synchronized across processes via a sibling `.lock` file.
#[derive(Debug, Clone)]
pub(crate) struct TokenStore {
    path: PathBuf,
    lock_timeout: Duration,
}

impl TokenStore {
    /// Resolves the default token store path from `OX_MCP_TOKEN_STORE` or
    /// `$XDG_STATE_HOME/ox/mcp-tokens.json`.
    pub(crate) fn default_store() -> Result<Self, TokenStoreError> {
        let env_path = std::env::var_os(TOKEN_STORE_PATH_ENV);
        let path = resolve_default_store_path(env_path.as_deref(), xdg::state_home())?;
        Ok(Self::new(path))
    }

    /// Creates a token store backed by `path`.
    pub(crate) fn new(path: PathBuf) -> Self {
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

    /// Loads the stored token for `key` under an exclusive lock so concurrent refreshes cannot
    /// expose stale state.
    #[cfg(test)]
    pub(crate) async fn load(&self, key: &str) -> Result<Option<StoredToken>, TokenStoreError> {
        let key = key.to_owned();
        let cancel = CancellationToken::new();
        self.with_exclusive_lock(&cancel, move |guard| async move { guard.get(&key) })
            .await
    }

    /// Persists `token` under `key` with an exclusive lock and atomic `0600` write.
    pub(crate) async fn save(&self, key: &str, token: StoredToken) -> Result<(), TokenStoreError> {
        let key = key.to_owned();
        let cancel = CancellationToken::new();
        self.with_exclusive_lock(&cancel, move |guard| async move { guard.set(key, token) })
            .await
    }

    /// Removes any stored token for `key` under an exclusive lock.
    #[cfg(test)]
    pub(crate) async fn delete(&self, key: &str) -> Result<bool, TokenStoreError> {
        let key = key.to_owned();
        let cancel = CancellationToken::new();
        self.with_exclusive_lock(&cancel, move |guard| async move { guard.remove(&key) })
            .await
    }

    /// Runs `f` while holding an exclusive cross-process OS lock on `<path>.lock`.
    ///
    /// Callers must re-read disk state through [`TokenStoreGuard`] after entering `f` so
    /// concurrent `ox` processes observe updates written by a preceding lock holder.
    pub(crate) async fn with_exclusive_lock<T, E, Fut, F>(
        &self,
        cancel: &CancellationToken,
        f: F,
    ) -> Result<T, E>
    where
        E: From<TokenStoreError>,
        F: FnOnce(TokenStoreGuard) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        if cancel.is_cancelled() {
            return Err(E::from(TokenStoreError::Cancelled));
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
        .map_err(|err| {
            E::from(TokenStoreError::Io {
                path: self.path.clone(),
                source: std::io::Error::other(err.to_string()),
            })
        })?
        .map_err(E::from)?;

        let guard = TokenStoreGuard {
            path: self.path.clone(),
            _lock_file: lock_file,
        };
        f(guard).await
    }
}

/// Computes the canonical token-store key from an MCP server URL and optional configured
/// `client_id`.
pub(crate) fn token_store_key(server_url: &str, client_id: Option<&str>) -> String {
    let normalized_url = normalize_resource_url(server_url);
    match client_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{normalized_url}|{id}"),
        None => normalized_url,
    }
}

/// Normalizes an HTTP(S) resource URL for stable keying and RFC 8707 `resource` parameters.
pub(crate) fn normalize_resource_url(raw: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(raw.trim()) else {
        return raw.trim().trim_end_matches('/').to_owned();
    };
    parsed.set_query(None);
    parsed.set_fragment(None);
    let trimmed_path = parsed.path().trim_end_matches('/').to_owned();
    if trimmed_path.is_empty() {
        parsed.set_path("");
    } else {
        parsed.set_path(&trimmed_path);
    }
    parsed.as_str().trim_end_matches('/').to_owned()
}

fn resolve_default_store_path(
    override_path: Option<&OsStr>,
    state_home: Option<PathBuf>,
) -> Result<PathBuf, TokenStoreError> {
    xdg::resolve_state_path_from(None, override_path, state_home, "mcp-tokens.json")
        .ok_or(TokenStoreError::NoStateDir)
}

fn acquire_exclusive_lock(
    lock_path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<File, TokenStoreError> {
    if cancel.is_cancelled() {
        return Err(TokenStoreError::Cancelled);
    }
    let file = open_private_lock_file(lock_path).map_err(|source| TokenStoreError::Io {
        path: lock_path.to_path_buf(),
        source,
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err(TokenStoreError::Cancelled);
        }
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(TokenStoreError::LockTimeout {
                        path: lock_path.to_path_buf(),
                    });
                }
                std::thread::sleep(LOCK_POLL_INTERVAL);
            }
            Err(TryLockError::Error(source)) => {
                return Err(TokenStoreError::Io {
                    path: lock_path.to_path_buf(),
                    source,
                });
            }
        }
    }
}

fn read_store_file(path: &Path) -> Result<TokenStoreFile, TokenStoreError> {
    let Some(raw) = read_optional(path).map_err(|source| TokenStoreError::Io {
        path: path.to_path_buf(),
        source,
    })?
    else {
        return Ok(TokenStoreFile {
            version: TOKEN_STORE_VERSION,
            tokens: BTreeMap::new(),
        });
    };
    if raw.trim().is_empty() {
        return Ok(TokenStoreFile {
            version: TOKEN_STORE_VERSION,
            tokens: BTreeMap::new(),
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
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{
        StoredToken, TokenStore, TokenStoreError, normalize_resource_url,
        resolve_default_store_path, token_store_key,
    };

    #[test]
    fn stored_token_debug_redacts_secrets() {
        let token = sample_token("access-secret-value");
        let debug = format!("{token:?}");
        assert!(!debug.contains("access-secret-value"));
        assert!(!debug.contains("refresh-secret-value"));
        assert!(!debug.contains("client-secret-value"));
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("client-1"));
    }

    #[test]
    fn token_store_key_normalizes_urls_and_includes_client_id() {
        assert_eq!(
            normalize_resource_url("HTTPS://Example.COM:443/mcp/?foo=bar#frag"),
            "https://example.com/mcp"
        );
        assert_eq!(
            normalize_resource_url("http://localhost:80/"),
            "http://localhost"
        );
        assert_eq!(
            token_store_key("https://example.com/mcp/", None),
            "https://example.com/mcp"
        );
        assert_eq!(
            token_store_key("https://example.com/mcp", Some("cid-1")),
            "https://example.com/mcp|cid-1"
        );
        assert_eq!(
            token_store_key("https://example.com/mcp", Some("   ")),
            "https://example.com/mcp"
        );
        assert_eq!(normalize_resource_url("  not-a-url/// "), "not-a-url");
    }

    #[test]
    fn resolve_default_store_path_prefers_override_and_falls_back_to_xdg_state() {
        assert_eq!(
            resolve_default_store_path(
                Some(OsStr::new("/tmp/custom-tokens.json")),
                Some(PathBuf::from("/tmp/state")),
            )
            .expect("override path"),
            PathBuf::from("/tmp/custom-tokens.json")
        );
        assert_eq!(
            resolve_default_store_path(Some(OsStr::new("")), Some(PathBuf::from("/tmp/state")))
                .expect("empty override falls back to xdg"),
            PathBuf::from("/tmp/state/ox/mcp-tokens.json")
        );
        let err = resolve_default_store_path(None, None).expect_err("missing state dir");
        assert!(matches!(err, TokenStoreError::NoStateDir));
    }

    #[tokio::test]
    async fn token_store_handles_empty_versionless_and_corrupt_files() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("tokens.json");
        let store = TokenStore::new(store_path.clone());

        // Whitespace-only file is treated as an empty store.
        std::fs::write(&store_path, "   \n\t ").expect("write whitespace");
        assert!(store.load("k").await.expect("load whitespace").is_none());

        // JSON omitting `version` defaults to TOKEN_STORE_VERSION and loads entries.
        std::fs::write(
            &store_path,
            r#"{"tokens":{"k":{"access_token":"tok-versionless"}}}"#,
        )
        .expect("write versionless");
        let loaded = store
            .load("k")
            .await
            .expect("load versionless")
            .expect("entry");
        assert_eq!(loaded.access_token, "tok-versionless");

        // Corrupt JSON surfaces TokenStoreError::Json.
        std::fs::write(&store_path, "{not-valid-json").expect("write corrupt");
        let err = store.load("k").await.expect_err("corrupt json must fail");
        assert!(matches!(err, TokenStoreError::Json(_)));
    }

    #[tokio::test]
    async fn token_store_roundtrips_with_0700_dir_and_0600_files() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("state").join("mcp-tokens.json");
        let store = TokenStore::new(store_path.clone());
        let key = token_store_key("https://mcp.example.com/v1/", Some("cli"));

        assert!(store.load(&key).await.expect("load empty").is_none());

        let token = sample_token("tok-1");
        store.save(&key, token.clone()).await.expect("save token");

        let dir_mode = std::fs::metadata(dir.path().join("state"))
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&store_path)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        let lock_mode = std::fs::metadata(dir.path().join("state").join("mcp-tokens.json.lock"))
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        assert_eq!(lock_mode, 0o600);

        let loaded = store.load(&key).await.expect("load saved");
        assert_eq!(loaded, Some(token));

        assert!(store.delete(&key).await.expect("delete existing"));
        assert!(!store.delete(&key).await.expect("delete missing"));
        assert!(store.load(&key).await.expect("load after delete").is_none());
    }

    #[tokio::test]
    async fn token_store_exclusive_lock_times_out_when_held() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("tokens.json");
        let store = TokenStore::new(store_path).with_lock_timeout(Duration::from_millis(80));
        let store_contender = store.clone();

        let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let holder = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            store
                .with_exclusive_lock(&cancel, move |guard| async move {
                    _ = acquired_tx.send(());
                    _ = release_rx.await;
                    drop(guard);
                    Ok::<(), TokenStoreError>(())
                })
                .await
                .expect("holder lock");
        });

        acquired_rx.await.expect("holder acquired lock");
        let err = store_contender
            .load("k")
            .await
            .expect_err("contender should time out");
        assert!(matches!(err, TokenStoreError::LockTimeout { .. }));

        _ = release_tx.send(());
        holder.await.expect("holder finished");
    }

    #[tokio::test]
    async fn token_store_exclusive_lock_honors_cancellation() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("tokens.json");
        let store = TokenStore::new(store_path).with_lock_timeout(Duration::from_secs(5));

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = store
            .with_exclusive_lock(&pre_cancelled, |_guard| async {
                Ok::<(), TokenStoreError>(())
            })
            .await
            .expect_err("pre-cancelled lock must fail");
        assert!(matches!(err, TokenStoreError::Cancelled));

        let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let holder_store = store.clone();
        let holder = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            holder_store
                .with_exclusive_lock(&cancel, move |guard| async move {
                    _ = acquired_tx.send(());
                    _ = release_rx.await;
                    drop(guard);
                    Ok::<(), TokenStoreError>(())
                })
                .await
                .expect("holder lock");
        });

        acquired_rx.await.expect("holder acquired lock");
        let cancel = CancellationToken::new();
        let cancel_contender = cancel.clone();
        let contender = tokio::spawn(async move {
            store
                .with_exclusive_lock(&cancel_contender, |_guard| async {
                    Ok::<(), TokenStoreError>(())
                })
                .await
        });

        tokio::task::yield_now().await;
        cancel.cancel();

        let err = tokio::time::timeout(Duration::from_secs(5), contender)
            .await
            .expect("cancelled contender timed out")
            .expect("join contender")
            .expect_err("contended cancelled lock must fail");
        assert!(matches!(err, TokenStoreError::Cancelled));

        _ = release_tx.send(());
        holder.await.expect("holder finished");
    }

    fn sample_token(access: &str) -> StoredToken {
        StoredToken {
            access_token: access.to_owned(),
            refresh_token: Some("refresh-secret-value".to_owned()),
            expires_at: Some(2_000_000_000),
            ttl_secs: Some(3600),
            client_id: Some("client-1".to_owned()),
            client_secret: Some("client-secret-value".to_owned()),
            token_endpoint: Some("https://auth.example.com/token".to_owned()),
            scopes: Some(vec!["read".to_owned()]),
        }
    }
}
