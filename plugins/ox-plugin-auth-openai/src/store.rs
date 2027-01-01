//! File-locked, owner-only (`0600`) persistent OpenAI OAuth token store.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const ACCOUNTS_FIELD: &str = "accounts";

/// Errors returned while reading, writing, or locking the OpenAI OAuth token store.
pub(crate) type TokenStoreError = ox_oauth::StoreError;

/// File-backed OpenAI OAuth token store synchronized across processes via a sibling `.lock` file.
pub(crate) type TokenStore = ox_oauth::LockedJsonMapStore<StoredToken>;

/// Exclusive lock guard permitting serialized read-modify-write operations on [`TokenStore`].
pub(crate) type TokenStoreGuard = ox_oauth::LockedJsonMapGuard<StoredToken>;

/// Opens a token store backed by `path` using the `"accounts"` map field.
pub(crate) const fn open_token_store(path: PathBuf) -> TokenStore {
    TokenStore::new(path, ACCOUNTS_FIELD)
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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{StoredToken, open_token_store};

    #[tokio::test]
    async fn open_token_store_roundtrips_under_accounts_field() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("openai-auth.json");
        let store = open_token_store(path.clone());
        let cancel = CancellationToken::new();
        let token = sample_token();

        store
            .save("default", token.clone(), &cancel)
            .await
            .expect("save token");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read json"))
                .expect("parse json");
        assert_eq!(raw["version"], 1);
        assert_eq!(
            raw["accounts"]["default"]["access_token"],
            "secret-access-token-xyz"
        );
        assert_eq!(raw["accounts"]["default"]["account_id"], "acct_test");

        let loaded = store.load("default", &cancel).await.expect("load token");
        assert_eq!(loaded, Some(token));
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
}
