//! Token lifecycle, proactive refresh, cross-process lock double-check, and auth RPC logic.

use std::collections::BTreeMap;
use std::time::Duration;

use ox_protocol::plugin::{
    AuthAccountParams, AuthLoginParams, AuthLoginResult, AuthLogoutResult, AuthResolveParams,
    AuthResolveResult, AuthStatusResult, ProviderWireHints,
};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigError, PluginConfig, build_http_client, plugin_user_agent};
use crate::device::{DEFAULT_DEVICE_TIMEOUT, run_device_login};
use crate::jwt::{JwtClaims, extract_claims, format_account_label};
use crate::oauth::{
    ChallengeEmitter, DEFAULT_CALLBACK_TIMEOUT, OAuthError, TokenResponse, refresh_access_token,
    run_pkce_login, unix_now_secs,
};
use crate::store::{StoredToken, TokenStore, TokenStoreError, TokenStoreGuard};

const DEFAULT_ACCOUNT_KEY: &str = "default";
const MAX_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 300;
const MIN_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 1;

/// Errors returned by [`AuthProvider`] operations.
#[derive(Debug, Error)]
pub(crate) enum ProviderError {
    /// Interactive login is required (maps to JSON-RPC `-32010`).
    #[error("{0}")]
    AuthRequired(String),
    /// Caller supplied invalid RPC parameters (maps to JSON-RPC `-32602`).
    #[error("{0}")]
    InvalidParams(String),
    /// In-flight operation was cancelled (maps to JSON-RPC `-32800`).
    #[error("authentication cancelled")]
    Cancelled,
    /// Configuration or HTTP client initialization error.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// OAuth protocol or transport error.
    #[error(transparent)]
    OAuth(#[from] OAuthError),
    /// Persistent token store error.
    #[error(transparent)]
    Store(#[from] TokenStoreError),
}

/// Manages OpenAI OAuth tokens, interactive login flows, and cross-process locked refresh.
pub(crate) struct AuthProvider {
    config: PluginConfig,
    http_client: reqwest::Client,
    store: TokenStore,
    refresh_lock: Mutex<()>,
    cache: Mutex<BTreeMap<String, StoredToken>>,
    callback_timeout: Duration,
    device_timeout: Duration,
}

impl AuthProvider {
    /// Validates `config`, constructs the hardened HTTP client, and initializes the token store.
    pub(crate) fn new(config: PluginConfig) -> Result<Self, ProviderError> {
        config.validate()?;
        let store_path = config.resolve_store_path()?;
        let http_client = build_http_client()?;
        Ok(Self {
            config,
            http_client,
            store: TokenStore::new(store_path),
            refresh_lock: Mutex::new(()),
            cache: Mutex::new(BTreeMap::new()),
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            device_timeout: DEFAULT_DEVICE_TIMEOUT,
        })
    }

    /// Resolves a fresh bearer token and transport headers for `params`.
    ///
    /// Performs proactive refresh within `min(300s, ttl / 2)` of expiry and forced refresh when
    /// `params.force_refresh` is `true`, serializing across tasks via `refresh_lock` and across
    /// processes via the exclusive `.lock` file with a disk re-read double-check.
    pub(crate) async fn resolve(
        &self,
        params: &AuthResolveParams,
        cancel: &CancellationToken,
    ) -> Result<AuthResolveResult, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let key = account_key(params.account.as_deref());
        let now = unix_now_secs();

        if !params.force_refresh {
            let guard = self.cache.lock().await;
            if let Some(token) = guard.get(&key)
                && !needs_refresh(token, now)
            {
                return Ok(self.build_resolve_result(token));
            }
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let now = unix_now_secs();
        let rejected_access_token = {
            let guard = self.cache.lock().await;
            if !params.force_refresh
                && let Some(token) = guard.get(&key)
                && !needs_refresh(token, now)
            {
                return Ok(self.build_resolve_result(token));
            }
            if params.force_refresh {
                guard.get(&key).map(|token| token.access_token.clone())
            } else {
                None
            }
        };

        let store_key = key.clone();
        let force_refresh = params.force_refresh;
        let issuer_base = self.config.issuer_base().to_owned();
        let client_id = self.config.client_id.clone();
        let account_id_override = self.config.account_id.clone();
        let http_client = self.http_client.clone();
        let cancel_clone = cancel.clone();

        let outcome: Result<StoredToken, ProviderError> = self
            .store
            .with_exclusive_lock(move |guard| async move {
                resolve_under_store_lock(
                    guard,
                    store_key,
                    force_refresh,
                    rejected_access_token.as_deref(),
                    &issuer_base,
                    &client_id,
                    account_id_override.as_deref(),
                    &http_client,
                    &cancel_clone,
                )
                .await
            })
            .await;

        match outcome {
            Ok(token) => {
                let result = self.build_resolve_result(&token);
                _ = self.cache.lock().await.insert(key, token);
                Ok(result)
            }
            Err(err @ ProviderError::AuthRequired(_)) => {
                _ = self.cache.lock().await.remove(&key);
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Runs interactive OpenAI OAuth login (`auto`, `browser`, or `device`) and stores the token.
    pub(crate) async fn login(
        &self,
        params: &AuthLoginParams,
        emitter: &ChallengeEmitter,
        cancel: &CancellationToken,
    ) -> Result<AuthLoginResult, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let token_resp = match params.method.as_deref().map(str::trim) {
            None | Some("" | "auto") => match run_pkce_login(
                &self.config,
                &self.http_client,
                params.no_browser,
                self.callback_timeout,
                emitter,
                cancel,
            )
            .await
            {
                Ok(resp) => resp,
                Err(OAuthError::CallbackBindAddrInUse { .. }) => run_device_login(
                    &self.config,
                    &self.http_client,
                    self.device_timeout,
                    emitter,
                    cancel,
                )
                .await
                .map_err(map_oauth_error)?,
                Err(err) => return Err(map_oauth_error(err)),
            },

            Some("browser") => match run_pkce_login(
                &self.config,
                &self.http_client,
                params.no_browser,
                self.callback_timeout,
                emitter,
                cancel,
            )
            .await
            {
                Ok(resp) => resp,
                Err(OAuthError::CallbackBindAddrInUse { addr }) => {
                    return Err(ProviderError::OAuth(OAuthError::Callback(format!(
                        "callback address `{addr}` is already in use; retry with `--device`"
                    ))));
                }
                Err(err) => return Err(map_oauth_error(err)),
            },

            Some("device") => run_device_login(
                &self.config,
                &self.http_client,
                self.device_timeout,
                emitter,
                cancel,
            )
            .await
            .map_err(map_oauth_error)?,

            Some(other) => {
                return Err(ProviderError::InvalidParams(format!(
                    "unsupported login method `{other}`: expected `auto`, `browser`, or `device`"
                )));
            }
        };

        let stored = build_stored_token(&self.config, token_resp)?;
        let key = account_key(params.account.as_deref());
        self.store.save(&key, stored.clone()).await?;
        _ = self.cache.lock().await.insert(key, stored.clone());

        let account_label =
            format_account_label(stored.email.as_deref(), stored.plan_type.as_deref());
        Ok(AuthLoginResult {
            authenticated: true,
            account_id: Some(stored.account_id),
            account_label,
            expires_at: stored.expires_at,
            message: Some("Signed in with OpenAI.".to_owned()),
        })
    }

    /// Reports the stored authentication status for `params`.
    pub(crate) async fn status(
        &self,
        params: &AuthAccountParams,
    ) -> Result<AuthStatusResult, ProviderError> {
        let key = account_key(params.account.as_deref());
        let Some(token) = self.store.load(&key).await? else {
            return Ok(AuthStatusResult {
                authenticated: false,
                account_id: None,
                account_label: None,
                expires_at: None,
                detail: Some("not signed in".to_owned()),
            });
        };

        let now = unix_now_secs();
        let expired = token.expires_at.is_some_and(|exp| exp <= now);
        let authenticated = !expired || token.refresh_token.is_some();
        let detail = if expired && token.refresh_token.is_some() {
            "access token expired (refreshable)"
        } else if expired {
            "session expired; sign in again"
        } else {
            "signed in"
        };

        let account_id = self
            .config
            .account_id
            .clone()
            .unwrap_or_else(|| token.account_id.clone());
        let account_label =
            format_account_label(token.email.as_deref(), token.plan_type.as_deref());

        Ok(AuthStatusResult {
            authenticated,
            account_id: Some(account_id),
            account_label,
            expires_at: token.expires_at,
            detail: Some(detail.to_owned()),
        })
    }

    /// Clears stored credentials for `params`.
    pub(crate) async fn logout(
        &self,
        params: &AuthAccountParams,
    ) -> Result<AuthLogoutResult, ProviderError> {
        let key = account_key(params.account.as_deref());
        let removed = self.store.delete(&key).await?;
        _ = self.cache.lock().await.remove(&key);
        let message = if removed {
            "Signed out of OpenAI."
        } else {
            "No stored OpenAI credentials found."
        };
        Ok(AuthLogoutResult {
            logged_out: removed,
            message: Some(message.to_owned()),
        })
    }

    fn build_resolve_result(&self, token: &StoredToken) -> AuthResolveResult {
        let account_id = self
            .config
            .account_id
            .clone()
            .unwrap_or_else(|| token.account_id.clone());
        let mut headers = BTreeMap::new();
        _ = headers.insert("ChatGPT-Account-Id".to_owned(), account_id);
        _ = headers.insert("User-Agent".to_owned(), plugin_user_agent());

        AuthResolveResult {
            token: Some(token.access_token.clone()),
            headers,
            base_url: Some(self.config.backend_base_url.clone()),
            expires_at: token.expires_at,
            wire_hints: Some(ProviderWireHints {
                omit_max_output_tokens: true,
                require_instructions: true,
            }),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the exclusive cross-process store lock across disk re-read and OAuth refresh"
)]
async fn resolve_under_store_lock(
    guard: TokenStoreGuard,
    store_key: String,
    force_refresh: bool,
    rejected_access_token: Option<&str>,
    issuer_base: &str,
    client_id: &str,
    account_id_override: Option<&str>,
    http_client: &reqwest::Client,
    cancel: &CancellationToken,
) -> Result<StoredToken, ProviderError> {
    let Some(disk_token) = guard.get(&store_key)? else {
        return Err(ProviderError::AuthRequired(
            "not authenticated with OpenAI; run `ox auth login`".to_owned(),
        ));
    };

    let now = unix_now_secs();
    if !force_refresh && !needs_refresh(&disk_token, now) {
        return Ok(disk_token);
    }

    // Double-check after acquiring the cross-process lock: if another process already rotated the
    // token, adopt it instead of double-spending a rotating refresh token.
    if force_refresh
        && rejected_access_token.is_some_and(|rejected| disk_token.access_token != rejected)
        && !needs_refresh(&disk_token, now)
    {
        return Ok(disk_token);
    }

    let Some(refresh_token) = disk_token.refresh_token.as_deref() else {
        _ = guard.remove(&store_key);
        return Err(ProviderError::AuthRequired(
            "OpenAI session expired and no refresh token is available; run `ox auth login`"
                .to_owned(),
        ));
    };

    let effective_issuer = disk_token
        .issuer
        .as_deref()
        .map_or(issuer_base, |s| s.trim().trim_end_matches('/'));
    let effective_client_id = disk_token.client_id.as_deref().unwrap_or(client_id);

    match refresh_access_token(
        http_client,
        effective_issuer,
        effective_client_id,
        refresh_token,
        cancel,
    )
    .await
    {
        Ok(refreshed) => {
            let updated = merge_refreshed_token(&disk_token, refreshed, account_id_override);
            guard.set(store_key, updated.clone())?;
            Ok(updated)
        }
        Err(OAuthError::InvalidGrant) => {
            _ = guard.remove(&store_key);
            Err(ProviderError::AuthRequired(
                "OpenAI refresh token was rejected; run `ox auth login` to sign in again"
                    .to_owned(),
            ))
        }
        Err(OAuthError::Cancelled) => Err(ProviderError::Cancelled),
        Err(err) => Err(ProviderError::OAuth(err)),
    }
}

fn account_key(account: Option<&str>) -> String {
    account
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| DEFAULT_ACCOUNT_KEY.to_owned(), str::to_owned)
}

fn needs_refresh(token: &StoredToken, now_secs: i64) -> bool {
    let Some(expires_at) = token.expires_at else {
        return false;
    };
    let window = proactive_refresh_window_secs(token.ttl_secs);
    now_secs >= expires_at.saturating_sub(window)
}

fn proactive_refresh_window_secs(ttl_secs: Option<u64>) -> i64 {
    let Some(ttl) = ttl_secs else {
        return MAX_PROACTIVE_REFRESH_WINDOW_SECS;
    };
    let half = i64::try_from(ttl / 2).unwrap_or(MAX_PROACTIVE_REFRESH_WINDOW_SECS);
    half.clamp(
        MIN_PROACTIVE_REFRESH_WINDOW_SECS,
        MAX_PROACTIVE_REFRESH_WINDOW_SECS,
    )
}

fn build_stored_token(
    config: &PluginConfig,
    resp: TokenResponse,
) -> Result<StoredToken, ProviderError> {
    let claims = extract_claims_from_tokens(resp.id_token.as_deref(), &resp.access_token);
    let (account_id, email, plan_type) = match (config.account_id.as_deref(), claims) {
        (Some(override_id), Ok(c)) => (override_id.to_owned(), c.email, c.plan_type),
        (Some(override_id), Err(_)) => (override_id.to_owned(), None, None),
        (None, Ok(c)) => (c.account_id, c.email, c.plan_type),
        (None, Err(err)) => return Err(ProviderError::OAuth(OAuthError::Jwt(err))),
    };

    Ok(StoredToken {
        access_token: resp.access_token,
        refresh_token: resp.refresh_token,
        id_token: resp.id_token,
        expires_at: resp.expires_at,
        ttl_secs: resp.ttl_secs,
        account_id,
        email,
        plan_type,
        issuer: Some(config.issuer_base().to_owned()),
        client_id: Some(config.client_id.clone()),
    })
}

fn merge_refreshed_token(
    previous: &StoredToken,
    refreshed: TokenResponse,
    account_id_override: Option<&str>,
) -> StoredToken {
    let claims =
        extract_claims_from_tokens(refreshed.id_token.as_deref(), &refreshed.access_token).ok();

    let account_id = account_id_override
        .map(str::to_owned)
        .or_else(|| claims.as_ref().map(|c| c.account_id.clone()))
        .unwrap_or_else(|| previous.account_id.clone());
    let email = claims
        .as_ref()
        .and_then(|c| c.email.clone())
        .or_else(|| previous.email.clone());
    let plan_type = claims
        .as_ref()
        .and_then(|c| c.plan_type.clone())
        .or_else(|| previous.plan_type.clone());

    StoredToken {
        access_token: refreshed.access_token,
        refresh_token: refreshed
            .refresh_token
            .or_else(|| previous.refresh_token.clone()),
        id_token: refreshed.id_token.or_else(|| previous.id_token.clone()),
        expires_at: refreshed.expires_at,
        ttl_secs: refreshed.ttl_secs,
        account_id,
        email,
        plan_type,
        issuer: previous.issuer.clone(),
        client_id: previous.client_id.clone(),
    }
}

fn extract_claims_from_tokens(
    id_token: Option<&str>,
    access_token: &str,
) -> Result<JwtClaims, crate::jwt::JwtError> {
    if let Some(id_tok) = id_token
        && let Ok(claims) = extract_claims(id_tok)
    {
        return Ok(claims);
    }
    extract_claims(access_token)
}

fn map_oauth_error(err: OAuthError) -> ProviderError {
    match err {
        OAuthError::Cancelled => ProviderError::Cancelled,
        other => ProviderError::OAuth(other),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ox_protocol::plugin::AuthResolveParams;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{AuthProvider, ProviderError};
    use crate::config::PluginConfig;
    use crate::oauth::unix_now_secs;
    use crate::store::{StoredToken, TokenStore};

    fn make_jwt(account_id: &str, email: &str, plan: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "email": email,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": account_id,
                    "chatgpt_plan_type": plan,
                }
            })
            .to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    #[tokio::test]
    async fn resolve_adopts_token_rotated_by_another_process_without_calling_oauth_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());

        let now = unix_now_secs();
        let initial = StoredToken {
            access_token: "token-v1".to_owned(),
            refresh_token: Some("refresh-v1".to_owned()),
            id_token: None,
            expires_at: Some(now + 3600),
            ttl_secs: Some(3600),
            account_id: "acct_peer".to_owned(),
            email: Some("peer@example.com".to_owned()),
            plan_type: Some("pro".to_owned()),
            issuer: Some(server.uri()),
            client_id: Some("app_test".to_owned()),
        };
        store
            .save("default", initial.clone())
            .await
            .expect("save v1");

        let config = PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        };
        let provider = AuthProvider::new(config).expect("provider");
        let cancel = CancellationToken::new();

        // Populate in-memory cache with token-v1.
        let first = provider
            .resolve(
                &AuthResolveParams {
                    provider: "openai".to_owned(),
                    wire: "openai-responses".to_owned(),
                    force_refresh: false,
                    account: None,
                },
                &cancel,
            )
            .await
            .expect("initial resolve");
        assert_eq!(first.token.as_deref(), Some("token-v1"));

        // Simulate another process rotating the token on disk.
        let rotated = StoredToken {
            access_token: "token-v2".to_owned(),
            refresh_token: Some("refresh-v2".to_owned()),
            ..initial
        };
        store.save("default", rotated).await.expect("save v2");

        // Forced refresh (e.g. after 401 on token-v1) should adopt token-v2 from disk without
        // hitting /oauth/token.
        let second = provider
            .resolve(
                &AuthResolveParams {
                    provider: "openai".to_owned(),
                    wire: "openai-responses".to_owned(),
                    force_refresh: true,
                    account: None,
                },
                &cancel,
            )
            .await
            .expect("adopt rotated token");
        assert_eq!(second.token.as_deref(), Some("token-v2"));
        assert_eq!(
            second.headers.get("ChatGPT-Account-Id").map(String::as_str),
            Some("acct_peer")
        );
        assert_eq!(
            second.headers.get("User-Agent").map(String::as_str),
            Some(format!("oxide-code/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
    }

    #[tokio::test]
    async fn resolve_clears_store_and_returns_auth_required_on_invalid_grant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "refresh token reused"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());

        let expired = StoredToken {
            access_token: make_jwt("acct_revoked", "user@example.com", "plus"),
            refresh_token: Some("revoked-refresh".to_owned()),
            id_token: None,
            expires_at: Some(unix_now_secs() - 60),
            ttl_secs: Some(3600),
            account_id: "acct_revoked".to_owned(),
            email: Some("user@example.com".to_owned()),
            plan_type: Some("plus".to_owned()),
            issuer: Some(server.uri()),
            client_id: Some("app_test".to_owned()),
        };
        store.save("default", expired).await.expect("save expired");

        let config = PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        };
        let provider = AuthProvider::new(config).expect("provider");
        let cancel = CancellationToken::new();

        let err = provider
            .resolve(
                &AuthResolveParams {
                    provider: "openai".to_owned(),
                    wire: "openai-responses".to_owned(),
                    force_refresh: false,
                    account: None,
                },
                &cancel,
            )
            .await
            .expect_err("invalid_grant must return AuthRequired");
        assert!(matches!(err, ProviderError::AuthRequired(_)));
        assert_eq!(
            store
                .load("default")
                .await
                .expect("load after invalid_grant"),
            None,
            "stored token must be cleared on invalid_grant"
        );
    }
}
