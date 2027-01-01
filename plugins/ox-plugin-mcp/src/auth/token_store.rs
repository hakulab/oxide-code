//! File-locked, owner-only (`0600`) persistent OAuth token store.

use std::ffi::OsStr;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
#[cfg(test)]
use std::time::Duration;

use ox_oauth::{LockedJsonMapGuard, LockedJsonMapStore, StoreError};
use ox_sys::xdg;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Environment variable overriding the default token store file path (primarily for tests).
pub(crate) const TOKEN_STORE_PATH_ENV: &str = "OX_MCP_TOKEN_STORE";

const TOKENS_FIELD: &str = "tokens";

/// Errors returned while reading, writing, or locking the OAuth token store.
#[derive(Debug, Error)]
pub(crate) enum TokenStoreError {
    /// Could not determine a state directory for persisting tokens.
    #[error("unable to determine XDG state directory for OAuth token store")]
    NoStateDir,
    /// Underlying locked JSON store operation failed.
    #[error(transparent)]
    Store(#[from] StoreError),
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

/// Exclusive lock guard permitting serialized read-modify-write operations on [`TokenStore`].
pub(crate) type TokenStoreGuard = LockedJsonMapGuard<StoredToken>;

/// File-backed OAuth token store synchronized across processes via a sibling `.lock` file.
#[derive(Debug, Clone)]
pub(crate) struct TokenStore {
    inner: LockedJsonMapStore<StoredToken>,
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
    pub(crate) const fn new(path: PathBuf) -> Self {
        Self {
            inner: LockedJsonMapStore::new(path, TOKENS_FIELD),
        }
    }

    /// Overrides the maximum duration to wait when acquiring the exclusive `.lock` file.
    #[cfg(test)]
    pub(crate) fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.with_lock_timeout(timeout);
        self
    }

    /// Loads the stored token for `key` under an exclusive lock so concurrent refreshes cannot
    /// expose stale state.
    #[cfg(test)]
    pub(crate) async fn load(&self, key: &str) -> Result<Option<StoredToken>, TokenStoreError> {
        let cancel = CancellationToken::new();
        Ok(self.inner.load(key, &cancel).await?)
    }

    /// Persists `token` under `key` with an exclusive lock and atomic `0600` write.
    pub(crate) async fn save(&self, key: &str, token: StoredToken) -> Result<(), TokenStoreError> {
        let cancel = CancellationToken::new();
        Ok(self.inner.save(key, token, &cancel).await?)
    }

    /// Removes any stored token for `key` under an exclusive lock.
    #[cfg(test)]
    pub(crate) async fn delete(&self, key: &str) -> Result<bool, TokenStoreError> {
        let cancel = CancellationToken::new();
        Ok(self.inner.delete(key, &cancel).await?)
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
        let guard = self
            .inner
            .lock(cancel)
            .await
            .map_err(TokenStoreError::from)?;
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::time::Duration;

    use ox_oauth::StoreError;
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
    async fn token_store_roundtrips_under_tokens_field_and_surfaces_lock_errors() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("state").join("mcp-tokens.json");
        let store =
            TokenStore::new(store_path.clone()).with_lock_timeout(Duration::from_millis(80));
        let key = token_store_key("https://mcp.example.com/v1/", Some("cli"));

        assert!(store.load(&key).await.expect("load empty").is_none());

        let token = sample_token("tok-1");
        store.save(&key, token.clone()).await.expect("save token");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&store_path).expect("read json"))
                .expect("parse json");
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["tokens"][&key]["access_token"], "tok-1");

        let loaded = store.load(&key).await.expect("load saved");
        assert_eq!(loaded, Some(token));

        assert!(store.delete(&key).await.expect("delete existing"));
        assert!(!store.delete(&key).await.expect("delete missing"));
        assert!(store.load(&key).await.expect("load after delete").is_none());

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = store
            .with_exclusive_lock(&pre_cancelled, |_guard| async {
                Ok::<(), TokenStoreError>(())
            })
            .await
            .expect_err("pre-cancelled lock must fail");
        assert!(matches!(err, TokenStoreError::Store(StoreError::Cancelled)));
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
