//! Token lifecycle, proactive refresh, cross-process lock double-check, and auth RPC logic.

use std::collections::BTreeMap;

use ox_protocol::plugin::{
    AuthAccountParams, AuthLoginParams, AuthLoginResult, AuthLogoutResult, AuthResolveParams,
    AuthResolveResult, AuthStatusResult, ProviderWireHints,
};
use thiserror::Error;
use tokio::sync::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigError, ORIGINATOR, PluginConfig, build_http_client, plugin_user_agent};
use crate::device::{DEFAULT_DEVICE_TIMEOUT, run_device_login};
use crate::jwt::{JwtClaims, JwtError, extract_claims, format_account_label};
use crate::oauth::{
    ChallengeEmitter, DEFAULT_CALLBACK_TIMEOUT, OAuthError, TokenResponse, open_browser_url,
    refresh_access_token, run_pkce_login, unix_now_secs,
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
    /// JWT payload decoding error.
    #[error(transparent)]
    Jwt(#[from] JwtError),
    /// Persistent token store error.
    #[error(transparent)]
    Store(TokenStoreError),
}

impl From<TokenStoreError> for ProviderError {
    fn from(err: TokenStoreError) -> Self {
        match err {
            TokenStoreError::Cancelled => Self::Cancelled,
            other => Self::Store(other),
        }
    }
}

/// Manages OpenAI OAuth tokens, interactive login flows, and cross-process locked refresh.
pub(crate) struct AuthProvider {
    config: PluginConfig,
    http_client: reqwest::Client,
    store: TokenStore,
    refresh_lock: Mutex<()>,
}

impl AuthProvider {
    /// Validates `config`, constructs the hardened HTTP client, and initializes the token store.
    pub(crate) fn new(mut config: PluginConfig) -> Result<Self, ProviderError> {
        config.validate()?;
        config.account_id = config.account_id.map(|id| id.trim().to_owned());
        let store_path = config.resolve_store_path()?;
        let http_client = build_http_client()?;
        Ok(Self {
            config,
            http_client,
            store: TokenStore::new(store_path),
            refresh_lock: Mutex::new(()),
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
        let snapshot_access_token = if let Some(token) = self.store.read_unlocked(&key)? {
            if can_reuse_token(&token, now, params.force_refresh, None) {
                return Ok(self.build_resolve_result(&token));
            }
            params.force_refresh.then_some(token.access_token)
        } else {
            None
        };

        let _refresh_guard = self.lock_refresh(cancel).await?;

        let now = unix_now_secs();
        let rejected_access_token = if let Some(token) = self.store.read_unlocked(&key)? {
            if can_reuse_token(
                &token,
                now,
                params.force_refresh,
                snapshot_access_token.as_deref(),
            ) {
                return Ok(self.build_resolve_result(&token));
            }
            params
                .force_refresh
                .then(|| snapshot_access_token.unwrap_or(token.access_token))
        } else {
            snapshot_access_token.filter(|_| params.force_refresh)
        };

        let store_guard = self.store.lock(cancel).await?;
        let token = self
            .resolve_under_store_lock(
                &store_guard,
                &key,
                params.force_refresh,
                rejected_access_token.as_deref(),
                cancel,
            )
            .await?;

        Ok(self.build_resolve_result(&token))
    }

    async fn resolve_under_store_lock(
        &self,
        guard: &TokenStoreGuard,
        store_key: &str,
        force_refresh: bool,
        rejected_access_token: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<StoredToken, ProviderError> {
        let Some(disk_token) = guard.get(store_key)? else {
            return Err(ProviderError::AuthRequired(
                "not authenticated with OpenAI; run `ox auth login`".to_owned(),
            ));
        };

        // Double-check after acquiring the cross-process lock: if another process already rotated
        // the token, adopt it instead of double-spending a rotating refresh token.
        let now = unix_now_secs();
        if can_reuse_token(&disk_token, now, force_refresh, rejected_access_token) {
            return Ok(disk_token);
        }

        let Some(refresh_token) = disk_token.refresh_token.as_deref() else {
            _ = guard.remove(store_key);
            return Err(ProviderError::AuthRequired(
                "OpenAI session expired and no refresh token is available; run `ox auth login`"
                    .to_owned(),
            ));
        };

        let effective_issuer = disk_token
            .issuer
            .as_deref()
            .map_or(self.config.issuer_base(), |s| {
                s.trim().trim_end_matches('/')
            });
        let effective_client_id = disk_token
            .client_id
            .as_deref()
            .unwrap_or(self.config.client_id.as_str());

        match refresh_access_token(
            &self.http_client,
            effective_issuer,
            effective_client_id,
            refresh_token,
            cancel,
        )
        .await
        {
            Ok(refreshed) => {
                let updated = merge_refreshed_token(
                    &disk_token,
                    refreshed,
                    self.config.account_id.as_deref(),
                );
                guard.set(store_key.to_owned(), updated.clone())?;
                Ok(updated)
            }
            Err(OAuthError::InvalidGrant) => {
                _ = guard.remove(store_key);
                Err(ProviderError::AuthRequired(
                    "OpenAI refresh token was rejected; run `ox auth login` to sign in again"
                        .to_owned(),
                ))
            }
            Err(OAuthError::Cancelled) => Err(ProviderError::Cancelled),
            Err(err) => Err(ProviderError::OAuth(err)),
        }
    }

    /// Runs interactive OpenAI OAuth login (`auto`, `browser`, or `device`) and stores the token.
    pub(crate) async fn login(
        &self,
        params: &AuthLoginParams,
        emitter: &ChallengeEmitter,
        cancel: &CancellationToken,
    ) -> Result<AuthLoginResult, ProviderError> {
        self.login_with_hooks(
            params,
            emitter,
            cancel,
            prefer_device_login(),
            open_browser_url,
        )
        .await
    }

    async fn login_with_hooks<F>(
        &self,
        params: &AuthLoginParams,
        emitter: &ChallengeEmitter,
        cancel: &CancellationToken,
        headless: bool,
        open_browser: F,
    ) -> Result<AuthLoginResult, ProviderError>
    where
        F: FnOnce(&str) -> Result<(), String> + Send + 'static,
    {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let token_resp = match params.method.as_deref().map(str::trim) {
            None | Some("" | "auto") => {
                self.run_auto_login(params.no_browser, headless, emitter, cancel, open_browser)
                    .await?
            }

            Some("browser") => match run_pkce_login(
                &self.config,
                &self.http_client,
                params.no_browser,
                DEFAULT_CALLBACK_TIMEOUT,
                emitter,
                cancel,
                open_browser,
            )
            .await
            {
                Ok(resp) => resp,
                Err(OAuthError::CallbackBindAddrInUse { addr }) => {
                    return Err(ProviderError::OAuth(OAuthError::Callback(format!(
                        "callback address `{addr}` is already in use; retry with `--device`"
                    ))));
                }
                Err(OAuthError::BrowserLaunchFailed(err)) => {
                    return Err(ProviderError::OAuth(OAuthError::BrowserLaunchFailed(
                        format!("{err}; retry with `--no-browser` or `--device`"),
                    )));
                }
                Err(err) => return Err(map_oauth_error(err)),
            },

            Some("device") => run_device_login(
                &self.config,
                &self.http_client,
                DEFAULT_DEVICE_TIMEOUT,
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
        {
            let _refresh_guard = self.lock_refresh(cancel).await?;
            self.store.save(&key, stored.clone(), cancel).await?;
        }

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

    async fn run_auto_login<F>(
        &self,
        no_browser: bool,
        headless: bool,
        emitter: &ChallengeEmitter,
        cancel: &CancellationToken,
        open_browser: F,
    ) -> Result<TokenResponse, ProviderError>
    where
        F: FnOnce(&str) -> Result<(), String> + Send + 'static,
    {
        if !no_browser && headless {
            return run_device_login(
                &self.config,
                &self.http_client,
                DEFAULT_DEVICE_TIMEOUT,
                emitter,
                cancel,
            )
            .await
            .map_err(map_oauth_error);
        }

        match run_pkce_login(
            &self.config,
            &self.http_client,
            no_browser,
            DEFAULT_CALLBACK_TIMEOUT,
            emitter,
            cancel,
            open_browser,
        )
        .await
        {
            Ok(resp) => Ok(resp),
            Err(OAuthError::CallbackBindAddrInUse { .. } | OAuthError::BrowserLaunchFailed(_)) => {
                run_device_login(
                    &self.config,
                    &self.http_client,
                    DEFAULT_DEVICE_TIMEOUT,
                    emitter,
                    cancel,
                )
                .await
                .map_err(map_oauth_error)
            }
            Err(err) => Err(map_oauth_error(err)),
        }
    }

    /// Reports the stored authentication status for `params`.
    pub(crate) async fn status(
        &self,
        params: &AuthAccountParams,
        cancel: &CancellationToken,
    ) -> Result<AuthStatusResult, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let key = account_key(params.account.as_deref());
        let Some(token) = self.store.load(&key, cancel).await? else {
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
        cancel: &CancellationToken,
    ) -> Result<AuthLogoutResult, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let key = account_key(params.account.as_deref());
        let removed = {
            let _refresh_guard = self.lock_refresh(cancel).await?;
            self.store.delete(&key, cancel).await?
        };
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

    async fn lock_refresh(
        &self,
        cancel: &CancellationToken,
    ) -> Result<MutexGuard<'_, ()>, ProviderError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ProviderError::Cancelled),
            guard = self.refresh_lock.lock() => Ok(guard),
        }
    }

    fn build_resolve_result(&self, token: &StoredToken) -> AuthResolveResult {
        let account_id = self
            .config
            .account_id
            .clone()
            .unwrap_or_else(|| token.account_id.clone());
        let headers = BTreeMap::from([
            ("Accept".to_owned(), "text/event-stream".to_owned()),
            ("ChatGPT-Account-Id".to_owned(), account_id),
            (
                "OpenAI-Beta".to_owned(),
                "responses=experimental".to_owned(),
            ),
            ("User-Agent".to_owned(), plugin_user_agent()),
            ("originator".to_owned(), ORIGINATOR.to_owned()),
        ]);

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

fn account_key(account: Option<&str>) -> String {
    account
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| DEFAULT_ACCOUNT_KEY.to_owned(), str::to_owned)
}

fn can_reuse_token(
    token: &StoredToken,
    now_secs: i64,
    force_refresh: bool,
    rejected_access_token: Option<&str>,
) -> bool {
    if needs_refresh(token, now_secs) {
        return false;
    }
    !force_refresh || rejected_access_token.is_some_and(|rejected| token.access_token != rejected)
}

fn needs_refresh(token: &StoredToken, now_secs: i64) -> bool {
    let Some(expires_at) = token.expires_at else {
        return false;
    };
    if token.refresh_token.is_none() {
        return now_secs >= expires_at;
    }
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
        (None, Err(err)) => return Err(ProviderError::Jwt(err)),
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
) -> Result<JwtClaims, JwtError> {
    if let Some(id_tok) = id_token
        && let Ok(claims) = extract_claims(id_tok)
    {
        return Ok(claims);
    }
    extract_claims(access_token)
}

fn prefer_device_login() -> bool {
    prefer_device_login_with(|key| std::env::var(key).ok(), cfg!(target_os = "linux"))
}

fn prefer_device_login_with<F>(get_env: F, is_linux: bool) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let has_non_empty = |key: &str| get_env(key).is_some_and(|val| !val.trim().is_empty());
    if has_non_empty("SSH_CONNECTION") || has_non_empty("SSH_CLIENT") || has_non_empty("SSH_TTY") {
        return true;
    }
    is_linux && !has_non_empty("DISPLAY") && !has_non_empty("WAYLAND_DISPLAY")
}

fn map_oauth_error(err: OAuthError) -> ProviderError {
    match err {
        OAuthError::Cancelled => ProviderError::Cancelled,
        other => ProviderError::OAuth(other),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use ox_protocol::plugin::{AuthAccountParams, AuthLoginParams, AuthResolveParams};
    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{AuthProvider, ProviderError, prefer_device_login_with};
    use crate::config::PluginConfig;
    use crate::oauth::{OAuthError, unix_now_secs};
    use crate::store::{StoredToken, TokenStore};
    use crate::test_support::{make_jwt, recording_emitter};

    fn resolve_params(force_refresh: bool, account: Option<&str>) -> AuthResolveParams {
        AuthResolveParams {
            provider: "openai".to_owned(),
            wire: "openai-responses".to_owned(),
            force_refresh,
            account: account.map(str::to_owned),
        }
    }

    fn stored_token(
        access_token: &str,
        refresh_token: Option<&str>,
        expires_at: i64,
        issuer: &str,
        account_id: &str,
    ) -> StoredToken {
        StoredToken {
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.map(str::to_owned),
            id_token: None,
            expires_at: Some(expires_at),
            ttl_secs: Some(3600),
            account_id: account_id.to_owned(),
            email: Some("dev@example.com".to_owned()),
            plan_type: Some("pro".to_owned()),
            issuer: Some(issuer.to_owned()),
            client_id: Some("app_test".to_owned()),
        }
    }

    #[tokio::test]
    async fn resolve_proactively_refreshes_and_preserves_omitted_refresh_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("client_id=app_test"))
            .and(body_string_contains("refresh_token=keep-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "refreshed-access",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let cancel = CancellationToken::new();
        let near_expiry = unix_now_secs() + 60;
        store
            .save(
                "default",
                stored_token(
                    "stale-access",
                    Some("keep-refresh"),
                    near_expiry,
                    &server.uri(),
                    "acct_1",
                ),
                &cancel,
            )
            .await
            .expect("save");

        let provider = AuthProvider::new(PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let resolved = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("proactive refresh");
        assert_eq!(resolved.token.as_deref(), Some("refreshed-access"));

        let persisted = store
            .load("default", &cancel)
            .await
            .expect("load")
            .expect("token persisted");
        assert_eq!(persisted.access_token, "refreshed-access");
        assert_eq!(persisted.refresh_token.as_deref(), Some("keep-refresh"));
    }

    #[tokio::test]
    async fn resolve_keeps_stored_token_on_transient_500_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let cancel = CancellationToken::new();
        store
            .save(
                "default",
                stored_token(
                    "existing-access",
                    Some("valid-refresh"),
                    unix_now_secs() - 10,
                    &server.uri(),
                    "acct_500",
                ),
                &cancel,
            )
            .await
            .expect("save");

        let provider = AuthProvider::new(PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let err = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect_err("500 should fail");
        assert!(matches!(err, ProviderError::OAuth(_)));
        assert!(
            store
                .load("default", &cancel)
                .await
                .expect("load")
                .is_some(),
            "transient 500 must not delete stored credentials"
        );
    }

    #[tokio::test]
    async fn non_refreshable_token_is_used_until_exact_expiry_then_cleared() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let cancel = CancellationToken::new();
        let provider = AuthProvider::new(PluginConfig {
            issuer: "https://auth.openai.com".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        // Still valid (120s left, inside the 300s proactive window) -> must NOT trigger refresh.
        store
            .save(
                "default",
                stored_token(
                    "short-lived",
                    None,
                    unix_now_secs() + 120,
                    "https://auth.openai.com",
                    "acct_no_refresh",
                ),
                &cancel,
            )
            .await
            .expect("save");
        let resolved = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("valid non-refreshable token should resolve");
        assert_eq!(resolved.token.as_deref(), Some("short-lived"));

        // Expired without refresh token -> clears store and returns AuthRequired.
        store
            .save(
                "expired",
                stored_token(
                    "expired-tok",
                    None,
                    unix_now_secs() - 5,
                    "https://auth.openai.com",
                    "acct_expired",
                ),
                &cancel,
            )
            .await
            .expect("save expired");
        let err = provider
            .resolve(&resolve_params(false, Some("expired")), &cancel)
            .await
            .expect_err("expired non-refreshable token must fail");
        assert!(matches!(err, ProviderError::AuthRequired(_)));
        assert_eq!(store.load("expired", &cancel).await.expect("load"), None);
    }

    #[tokio::test]
    async fn concurrent_force_refresh_issues_single_oauth_token_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(50))
                    .set_body_json(json!({
                        "access_token": "rotated-once",
                        "refresh_token": "refresh-v2",
                        "expires_in": 3600
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let cancel = CancellationToken::new();
        store
            .save(
                "default",
                stored_token(
                    "initial-tok",
                    Some("refresh-v1"),
                    unix_now_secs() + 3600,
                    &server.uri(),
                    "acct_conc",
                ),
                &cancel,
            )
            .await
            .expect("save");

        let provider = Arc::new(
            AuthProvider::new(PluginConfig {
                issuer: server.uri(),
                client_id: "app_test".to_owned(),
                store_path: Some(store_path),
                ..PluginConfig::default()
            })
            .expect("provider"),
        );

        let initial = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("initial resolve");
        assert_eq!(initial.token.as_deref(), Some("initial-tok"));

        let params = resolve_params(true, None);
        let (r1, r2) = tokio::join!(
            provider.resolve(&params, &cancel),
            provider.resolve(&params, &cancel),
        );
        assert_eq!(r1.expect("r1").token.as_deref(), Some("rotated-once"));
        assert_eq!(r2.expect("r2").token.as_deref(), Some("rotated-once"));
    }

    #[tokio::test]
    async fn status_named_accounts_and_account_id_override() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let cancel = CancellationToken::new();
        let provider = AuthProvider::new(PluginConfig {
            account_id: Some("  acct_override  ".to_owned()),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let empty = provider
            .status(&AuthAccountParams::default(), &cancel)
            .await
            .expect("empty status");
        assert!(!empty.authenticated);

        store
            .save(
                "work",
                stored_token(
                    "work-tok",
                    Some("work-ref"),
                    unix_now_secs() - 10,
                    "https://auth.openai.com",
                    "acct_work",
                ),
                &cancel,
            )
            .await
            .expect("save work");
        let work_status = provider
            .status(
                &AuthAccountParams {
                    provider: None,
                    account: Some("work".to_owned()),
                },
                &cancel,
            )
            .await
            .expect("work status");
        assert!(work_status.authenticated);
        assert_eq!(work_status.account_id.as_deref(), Some("acct_override"));
        assert!(
            work_status
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("refreshable"))
        );

        store
            .save(
                "dead",
                stored_token(
                    "dead-tok",
                    None,
                    unix_now_secs() - 10,
                    "https://auth.openai.com",
                    "acct_dead",
                ),
                &cancel,
            )
            .await
            .expect("save dead");
        let dead_status = provider
            .status(
                &AuthAccountParams {
                    provider: None,
                    account: Some("dead".to_owned()),
                },
                &cancel,
            )
            .await
            .expect("dead status");
        assert!(!dead_status.authenticated);
        assert!(
            dead_status
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("expired"))
        );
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

        let cancel = CancellationToken::new();
        let initial = stored_token(
            "token-v1",
            Some("refresh-v1"),
            unix_now_secs() + 3600,
            &server.uri(),
            "acct_peer",
        );
        store
            .save("default", initial.clone(), &cancel)
            .await
            .expect("save");

        let provider = Arc::new(
            AuthProvider::new(PluginConfig {
                issuer: server.uri(),
                client_id: "app_test".to_owned(),
                store_path: Some(store_path),
                ..PluginConfig::default()
            })
            .expect("provider"),
        );

        let first = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("initial resolve");
        assert_eq!(first.token.as_deref(), Some("token-v1"));

        let peer_guard = store.lock(&cancel).await.expect("peer lock");
        let resolve_task = {
            let provider = Arc::clone(&provider);
            let cancel = cancel.clone();
            tokio::spawn(
                async move { provider.resolve(&resolve_params(true, None), &cancel).await },
            )
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while provider.refresh_lock.try_lock().is_ok() {
                assert!(
                    !resolve_task.is_finished(),
                    "resolve task exited before acquiring refresh_lock"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for resolve task to acquire refresh_lock");

        let rotated = StoredToken {
            access_token: "token-v2".to_owned(),
            refresh_token: Some("refresh-v2".to_owned()),
            ..initial
        };
        peer_guard
            .set("default".to_owned(), rotated)
            .expect("save v2");
        drop(peer_guard);

        let second = resolve_task
            .await
            .expect("resolve task join")
            .expect("adopt rotated token");
        assert_eq!(second.token.as_deref(), Some("token-v2"));
        assert_eq!(
            second.headers.get("ChatGPT-Account-Id").map(String::as_str),
            Some("acct_peer")
        );
    }

    #[tokio::test]
    async fn resolve_observes_account_switch_written_by_another_provider_instance() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let config = PluginConfig {
            issuer: "https://auth.openai.com".to_owned(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        };
        let provider_a = AuthProvider::new(config.clone()).expect("provider a");
        let provider_b = AuthProvider::new(config).expect("provider b");
        let cancel = CancellationToken::new();

        provider_a
            .store
            .save(
                "default",
                stored_token(
                    "token-account-a",
                    Some("refresh-a"),
                    unix_now_secs() + 3600,
                    "https://auth.openai.com",
                    "acct_a",
                ),
                &cancel,
            )
            .await
            .expect("save account a");

        let first = provider_a
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("resolve account a");
        assert_eq!(first.token.as_deref(), Some("token-account-a"));
        assert_eq!(
            first.headers.get("ChatGPT-Account-Id").map(String::as_str),
            Some("acct_a")
        );

        provider_b
            .store
            .save(
                "default",
                stored_token(
                    "token-account-b",
                    Some("refresh-b"),
                    unix_now_secs() + 3600,
                    "https://auth.openai.com",
                    "acct_b",
                ),
                &cancel,
            )
            .await
            .expect("save account b");

        let second = provider_a
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("resolve account b");
        assert_eq!(second.token.as_deref(), Some("token-account-b"));
        assert_eq!(
            second.headers.get("ChatGPT-Account-Id").map(String::as_str),
            Some("acct_b")
        );
    }

    #[tokio::test]
    async fn resolve_returns_auth_required_after_another_provider_instance_logs_out() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let config = PluginConfig {
            issuer: "https://auth.openai.com".to_owned(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        };
        let provider_a = AuthProvider::new(config.clone()).expect("provider a");
        let provider_b = AuthProvider::new(config).expect("provider b");
        let cancel = CancellationToken::new();

        provider_a
            .store
            .save(
                "default",
                stored_token(
                    "token-account-a",
                    Some("refresh-a"),
                    unix_now_secs() + 3600,
                    "https://auth.openai.com",
                    "acct_a",
                ),
                &cancel,
            )
            .await
            .expect("save account a");

        let resolved = provider_a
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect("resolve account a");
        assert_eq!(resolved.token.as_deref(), Some("token-account-a"));

        let logout = provider_b
            .logout(&AuthAccountParams::default(), &cancel)
            .await
            .expect("logout");
        assert!(logout.logged_out);

        let err = provider_a
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect_err("resolve after logout must require auth");
        assert!(matches!(err, ProviderError::AuthRequired(_)));
    }

    #[tokio::test]
    async fn concurrent_force_refresh_across_two_providers_issues_single_oauth_token_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(50))
                    .set_body_json(json!({
                        "access_token": "rotated-cross-provider",
                        "refresh_token": "refresh-v2",
                        "expires_in": 3600
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let config = PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        };
        let provider_a = AuthProvider::new(config.clone()).expect("provider a");
        let provider_b = AuthProvider::new(config).expect("provider b");

        let cancel = CancellationToken::new();
        provider_a
            .store
            .save(
                "default",
                stored_token(
                    "initial-tok",
                    Some("refresh-v1"),
                    unix_now_secs() + 3600,
                    &server.uri(),
                    "acct_cross",
                ),
                &cancel,
            )
            .await
            .expect("save");

        let params = resolve_params(true, None);
        let (r1, r2) = tokio::join!(
            provider_a.resolve(&params, &cancel),
            provider_b.resolve(&params, &cancel),
        );
        assert_eq!(
            r1.expect("r1").token.as_deref(),
            Some("rotated-cross-provider")
        );
        assert_eq!(
            r2.expect("r2").token.as_deref(),
            Some("rotated-cross-provider")
        );
    }

    #[test]
    fn prefer_device_login_detects_ssh_and_headless_linux() {
        struct Case {
            label: &'static str,
            env: &'static [(&'static str, &'static str)],
            is_linux: bool,
            expected: bool,
        }

        let cases = [
            Case {
                label: "local_macos",
                env: &[],
                is_linux: false,
                expected: false,
            },
            Case {
                label: "ssh_connection",
                env: &[("SSH_CONNECTION", "1 2 3 4")],
                is_linux: false,
                expected: true,
            },
            Case {
                label: "ssh_client",
                env: &[("SSH_CLIENT", "1 2 3")],
                is_linux: false,
                expected: true,
            },
            Case {
                label: "ssh_tty",
                env: &[("SSH_TTY", "/dev/pts/0")],
                is_linux: false,
                expected: true,
            },
            Case {
                label: "blank_ssh_ignored",
                env: &[("SSH_TTY", "   ")],
                is_linux: false,
                expected: false,
            },
            Case {
                label: "linux_headless",
                env: &[],
                is_linux: true,
                expected: true,
            },
            Case {
                label: "linux_x11",
                env: &[("DISPLAY", ":0")],
                is_linux: true,
                expected: false,
            },
            Case {
                label: "linux_wayland",
                env: &[("WAYLAND_DISPLAY", "wayland-0")],
                is_linux: true,
                expected: false,
            },
            Case {
                label: "linux_ssh_with_display",
                env: &[("SSH_CONNECTION", "1 2 3 4"), ("DISPLAY", ":0")],
                is_linux: true,
                expected: true,
            },
        ];

        for case in cases {
            let actual = prefer_device_login_with(
                |key| {
                    case.env
                        .iter()
                        .find(|&&(k, _)| k == key)
                        .map(|&(_, v)| v.to_owned())
                },
                case.is_linux,
            );
            assert_eq!(actual, case.expected, "case `{}`", case.label);
        }
    }

    async fn mount_device_and_token_mocks(server: &MockServer, account_id: &str, user_code: &str) {
        let id_token = make_jwt(account_id, "user@example.com", "plus");
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": format!("dev_{account_id}"),
                "user_code": user_code,
                "interval": 0
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "authorization_code": "device-code",
                "code_verifier": "device-verifier"
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "mock-access",
                "refresh_token": "mock-refresh",
                "id_token": id_token,
                "expires_in": 3600
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn login_auto_falls_back_to_device_on_browser_launch_failure_while_browser_reports_error()
    {
        let server = MockServer::start().await;
        mount_device_and_token_mocks(&server, "acct_browser_fallback", "OPEN-FALL").await;

        let dir = TempDir::new().expect("tempdir");
        let provider = AuthProvider::new(PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            callback_port: 0,
            store_path: Some(dir.path().join("openai-auth.json")),
            ..PluginConfig::default()
        })
        .expect("provider");

        // Explicit `browser` mode reports the launch error without emitting a PKCE challenge.
        let (browser_emitter, mut browser_challenges) = recording_emitter().await;
        let browser_err = provider
            .login_with_hooks(
                &AuthLoginParams {
                    provider: None,
                    method: Some("browser".to_owned()),
                    account: None,
                    no_browser: false,
                },
                &browser_emitter,
                &CancellationToken::new(),
                false,
                |_| Err("xdg-open missing".to_owned()),
            )
            .await
            .expect_err("explicit browser mode must surface launch error");
        assert!(matches!(
            browser_err,
            ProviderError::OAuth(OAuthError::BrowserLaunchFailed(ref msg))
                if msg.contains("xdg-open missing") && msg.contains("--device")
        ));
        drop(browser_emitter);
        assert!(
            browser_challenges.recv().await.is_none(),
            "failed browser launch must not emit a PKCE challenge"
        );

        // `auto` mode falls back to device-code flow and emits only the device challenge.
        let (auto_emitter, mut auto_challenges) = recording_emitter().await;
        let res = provider
            .login_with_hooks(
                &AuthLoginParams {
                    provider: None,
                    method: Some("auto".to_owned()),
                    account: None,
                    no_browser: false,
                },
                &auto_emitter,
                &CancellationToken::new(),
                false,
                |_| Err("xdg-open missing".to_owned()),
            )
            .await
            .expect("auto mode should fall back to device login");
        assert!(res.authenticated);
        assert_eq!(res.account_id.as_deref(), Some("acct_browser_fallback"));

        drop(auto_emitter);
        let challenge = tokio::time::timeout(Duration::from_secs(2), auto_challenges.recv())
            .await
            .expect("receive challenge timeout")
            .expect("device challenge");
        assert_eq!(challenge.user_code.as_deref(), Some("OPEN-FALL"));
        assert!(
            auto_challenges.recv().await.is_none(),
            "auto fallback must emit only the device-code challenge"
        );
    }

    #[tokio::test]
    async fn login_auto_headless_selects_device_and_no_browser_keeps_pkce() {
        let server = MockServer::start().await;
        mount_device_and_token_mocks(&server, "acct_headless", "HEAD-LESS").await;

        let dir = TempDir::new().expect("tempdir");
        let provider = AuthProvider::new(PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            callback_port: 0,
            store_path: Some(dir.path().join("openai-auth.json")),
            ..PluginConfig::default()
        })
        .expect("provider");

        // Headless `auto` with `no_browser = false` goes straight to device login without
        // invoking the browser hook.
        let (emitter, mut challenges) = recording_emitter().await;
        let device_res = provider
            .login_with_hooks(
                &AuthLoginParams {
                    provider: None,
                    method: Some("auto".to_owned()),
                    account: None,
                    no_browser: false,
                },
                &emitter,
                &CancellationToken::new(),
                true,
                |_| panic!("headless auto mode must not open browser"),
            )
            .await
            .expect("headless auto mode should complete via device login");
        assert!(device_res.authenticated);
        let device_challenge = tokio::time::timeout(Duration::from_secs(2), challenges.recv())
            .await
            .expect("receive device challenge")
            .expect("challenge");
        assert_eq!(device_challenge.user_code.as_deref(), Some("HEAD-LESS"));

        // Headless `auto` with `no_browser = true` preserves PKCE loopback login (escape hatch
        // for SSH port forwarding) without invoking the browser hook.
        let (pkce_emitter, mut pkce_challenges) = recording_emitter().await;
        let driver = tokio::spawn(async move {
            let challenge = tokio::time::timeout(Duration::from_secs(2), pkce_challenges.recv())
                .await
                .expect("receive pkce challenge")
                .expect("pkce challenge");
            assert_eq!(challenge.user_code, None);
            let auth_url = reqwest::Url::parse(
                challenge
                    .verification_url
                    .as_deref()
                    .expect("verification_url"),
            )
            .expect("parse auth url");
            let query: std::collections::BTreeMap<_, _> =
                auth_url.query_pairs().into_owned().collect();
            let redirect_uri = query.get("redirect_uri").expect("redirect_uri");
            let state = query.get("state").expect("state");
            let resp = reqwest::Client::new()
                .get(format!("{redirect_uri}?code=pkce-ssh-code&state={state}"))
                .send()
                .await
                .expect("send pkce callback");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
        });

        let pkce_res = provider
            .login_with_hooks(
                &AuthLoginParams {
                    provider: None,
                    method: Some("auto".to_owned()),
                    account: None,
                    no_browser: true,
                },
                &pkce_emitter,
                &CancellationToken::new(),
                true,
                |_| panic!("no_browser must not open browser"),
            )
            .await
            .expect("headless auto with no_browser should complete via PKCE");
        driver.await.expect("driver");
        assert!(pkce_res.authenticated);
        assert_eq!(pkce_res.account_id.as_deref(), Some("acct_headless"));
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

        let cancel = CancellationToken::new();
        let expired = stored_token(
            &make_jwt("acct_revoked", "user@example.com", "plus"),
            Some("revoked-refresh"),
            unix_now_secs() - 60,
            &server.uri(),
            "acct_revoked",
        );
        store
            .save("default", expired, &cancel)
            .await
            .expect("save expired");

        let provider = AuthProvider::new(PluginConfig {
            issuer: server.uri(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let err = provider
            .resolve(&resolve_params(false, None), &cancel)
            .await
            .expect_err("invalid_grant must return AuthRequired");
        assert!(matches!(err, ProviderError::AuthRequired(_)));
        assert_eq!(
            store
                .load("default", &cancel)
                .await
                .expect("load after invalid_grant"),
            None,
            "stored token must be cleared on invalid_grant"
        );
    }

    #[tokio::test]
    async fn resolve_honors_cancel_while_waiting_on_refresh_lock() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let provider = AuthProvider::new(PluginConfig {
            issuer: "https://auth.example.com".to_owned(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let _held = provider.refresh_lock.lock().await;
        let cancel = CancellationToken::new();
        let params = resolve_params(false, None);
        let mut resolve_fut = Box::pin(provider.resolve(&params, &cancel));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            resolve_fut.as_mut().poll(&mut cx).is_pending(),
            "resolve should wait while refresh_lock is held"
        );

        cancel.cancel();
        let err = resolve_fut
            .await
            .expect_err("cancelled resolve must return error");
        assert!(matches!(err, ProviderError::Cancelled));
    }

    #[tokio::test]
    async fn resolve_honors_cancel_while_waiting_on_store_lock() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let provider = Arc::new(
            AuthProvider::new(PluginConfig {
                issuer: "https://auth.openai.com".to_owned(),
                client_id: "app_test".to_owned(),
                store_path: Some(store_path),
                ..PluginConfig::default()
            })
            .expect("provider"),
        );

        let _held = store
            .lock(&CancellationToken::new())
            .await
            .expect("hold store lock");
        let cancel = CancellationToken::new();
        let cancel_resolve = cancel.clone();
        let provider_task = Arc::clone(&provider);
        let task = tokio::spawn(async move {
            provider_task
                .resolve(&resolve_params(false, None), &cancel_resolve)
                .await
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while provider.refresh_lock.try_lock().is_ok() {
                assert!(
                    !task.is_finished(),
                    "resolve task exited before blocking on store lock"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for resolve task to reach store lock");

        cancel.cancel();
        let err = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancelled resolve timed out")
            .expect("join resolve")
            .expect_err("cancelled resolve must return error");
        assert!(matches!(err, ProviderError::Cancelled));
    }

    #[tokio::test]
    async fn status_honors_cancellation_while_waiting_on_store_lock() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let store = TokenStore::new(store_path.clone());
        let provider = AuthProvider::new(PluginConfig {
            issuer: "https://auth.openai.com".to_owned(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let _store_held = store
            .lock(&CancellationToken::new())
            .await
            .expect("hold store lock");

        let cancel = CancellationToken::new();
        let params = AuthAccountParams::default();
        let mut status_fut = Box::pin(provider.status(&params, &cancel));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            status_fut.as_mut().poll(&mut cx).is_pending(),
            "status should park while store lock is held"
        );

        cancel.cancel();
        let err = tokio::time::timeout(Duration::from_secs(2), status_fut)
            .await
            .expect("cancelled status timed out")
            .expect_err("cancelled status must fail");
        assert!(matches!(err, ProviderError::Cancelled));
    }

    #[tokio::test]
    async fn logout_honors_cancellation_while_waiting_on_refresh_lock() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let provider = AuthProvider::new(PluginConfig {
            issuer: "https://auth.openai.com".to_owned(),
            client_id: "app_test".to_owned(),
            store_path: Some(store_path),
            ..PluginConfig::default()
        })
        .expect("provider");

        let _refresh_held = provider.refresh_lock.lock().await;
        let cancel = CancellationToken::new();
        let params = AuthAccountParams::default();
        let mut logout_fut = Box::pin(provider.logout(&params, &cancel));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            logout_fut.as_mut().poll(&mut cx).is_pending(),
            "logout should park while refresh_lock is held"
        );

        cancel.cancel();
        let err = logout_fut.await.expect_err("cancelled logout must fail");
        assert!(matches!(err, ProviderError::Cancelled));
    }
}
