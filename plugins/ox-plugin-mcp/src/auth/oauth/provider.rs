//! Non-interactive OAuth 2.1 bearer token provider with file-locked silent refresh.

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::discovery::{allows_loopback_http, discover_endpoints};
use super::token::refresh_access_token;
use super::{OAuthError, resolve_client_secret, unix_now_secs};
use crate::auth::token_store::{
    StoredToken, TokenStore, TokenStoreError, TokenStoreGuard, token_store_key,
};
use crate::config::OAuthConfig;
use crate::mcp::{McpError, auth_required_message};

const MAX_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 60;
const MIN_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 1;

/// Cached in-process token state paired with a monotonic generation counter for single-flight 401
/// refresh deduplication.
#[derive(Default)]
struct OAuthMemoryState {
    token: Option<StoredToken>,
    generation: u64,
}

/// Non-interactive OAuth 2.1 bearer token provider with file-locked silent refresh.
pub(crate) struct OAuthTokenProvider {
    server_name: String,
    server_url: String,
    oauth_config: OAuthConfig,
    http_client: reqwest::Client,
    token_store: TokenStore,
    store_key: String,
    refresh_lock: Mutex<()>,
    state: Mutex<OAuthMemoryState>,
}

impl OAuthTokenProvider {
    /// Creates a new OAuth token provider for `server_name` backed by `token_store`.
    pub(crate) fn new(
        server_name: impl Into<String>,
        server_url: impl Into<String>,
        oauth_config: OAuthConfig,
        http_client: reqwest::Client,
        token_store: TokenStore,
    ) -> Self {
        let server_url = server_url.into();
        let store_key = token_store_key(&server_url, oauth_config.client_id.as_deref());
        Self {
            server_name: server_name.into(),
            server_url,
            oauth_config,
            http_client,
            token_store,
            store_key,
            refresh_lock: Mutex::new(()),
            state: Mutex::new(OAuthMemoryState::default()),
        }
    }

    /// Verifies that a valid (or silently refreshable) token is available without ever blocking on
    /// interactive browser authorization.
    pub(crate) async fn ensure_authenticated_non_interactive(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), McpError> {
        _ = self.get_token(cancel).await?;
        Ok(())
    }

    /// Returns a fresh bearer access token and its generation counter, performing a file-locked
    /// silent refresh if the cached token is expired or within the proactive refresh window.
    pub(crate) async fn get_token(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(String, u64), McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let now = unix_now_secs();
        {
            let guard = self.state.lock().await;
            if let Some(token) = &guard.token
                && !needs_refresh(token, now)
            {
                return Ok((token.access_token.clone(), guard.generation));
            }
        }

        let _refresh_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            guard = self.refresh_lock.lock() => guard,
        };
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let now = unix_now_secs();
        {
            let guard = self.state.lock().await;
            if let Some(token) = &guard.token
                && !needs_refresh(token, now)
            {
                return Ok((token.access_token.clone(), guard.generation));
            }
        }

        self.load_or_refresh_locked(None, cancel).await
    }

    /// Performs a single-flight silent refresh after receiving HTTP 401 for `failed_generation`.
    pub(crate) async fn refresh_after_401(
        &self,
        failed_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<String, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let _refresh_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            guard = self.refresh_lock.lock() => guard,
        };
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let failed_access_token = {
            let guard = self.state.lock().await;
            if guard.generation > failed_generation
                && let Some(token) = &guard.token
            {
                return Ok(token.access_token.clone());
            }
            guard.token.as_ref().map(|t| t.access_token.clone())
        };

        let (token, _gen) = self
            .load_or_refresh_locked(failed_access_token.as_deref(), cancel)
            .await?;
        Ok(token)
    }

    async fn load_or_refresh_locked(
        &self,
        rejected_access_token: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(String, u64), McpError> {
        let store_key = self.store_key.clone();
        let server_name = self.server_name.clone();
        let server_url = self.server_url.clone();
        let oauth_config = self.oauth_config.clone();
        let http_client = self.http_client.clone();
        let rejected = rejected_access_token.map(str::to_owned);
        let cancel = cancel.clone();

        let refresh_outcome: Result<StoredToken, OAuthRefreshOutcome> = self
            .token_store
            .with_exclusive_lock(move |guard| async move {
                refresh_under_store_lock(
                    guard,
                    store_key,
                    &server_url,
                    &oauth_config,
                    &http_client,
                    rejected.as_deref(),
                    &cancel,
                )
                .await
            })
            .await;

        match refresh_outcome {
            Ok(token) => {
                let mut state = self.state.lock().await;
                let access = token.access_token.clone();
                state.token = Some(token);
                state.generation = state.generation.saturating_add(1);
                Ok((access, state.generation))
            }
            Err(OAuthRefreshOutcome::AuthRequired) => {
                let mut state = self.state.lock().await;
                state.token = None;
                Err(McpError::AuthRequired {
                    message: auth_required_message(&server_name),
                    server: server_name,
                })
            }
            Err(OAuthRefreshOutcome::Other(OAuthError::Cancelled)) => Err(McpError::Cancelled),
            Err(OAuthRefreshOutcome::Other(err)) => Err(McpError::AuthCommand {
                reason: err.to_string(),
            }),
        }
    }
}

async fn refresh_under_store_lock(
    guard: TokenStoreGuard,
    store_key: String,
    server_url: &str,
    oauth_config: &OAuthConfig,
    http_client: &reqwest::Client,
    rejected: Option<&str>,
    cancel: &CancellationToken,
) -> Result<StoredToken, OAuthRefreshOutcome> {
    let Some(current) = guard.get(&store_key)? else {
        return Err(OAuthRefreshOutcome::AuthRequired);
    };

    let now = unix_now_secs();
    let is_rejected = rejected.is_some_and(|bad| current.access_token == bad);

    // Another `ox` process may have already rotated the token while we waited for the
    // cross-process lock, so adopt it without double-spending the refresh token.
    if !is_rejected && !needs_refresh(&current, now) {
        return Ok(current);
    }

    let Some(refresh_token) = current.refresh_token.clone() else {
        _ = guard.remove(&store_key)?;
        return Err(OAuthRefreshOutcome::AuthRequired);
    };

    let client_id = oauth_config
        .client_id
        .clone()
        .or_else(|| current.client_id.clone());
    let Some(client_id) = client_id else {
        _ = guard.remove(&store_key)?;
        return Err(OAuthRefreshOutcome::AuthRequired);
    };

    let client_secret = resolve_client_secret(oauth_config, &current)
        .await
        .map_err(OAuthRefreshOutcome::Other)?;

    let (token_endpoint, allow_loopback_http) = if let Some(ep) = current.token_endpoint.clone() {
        let allow =
            allows_loopback_http(server_url, oauth_config).map_err(OAuthRefreshOutcome::Other)?;
        (ep, allow)
    } else {
        let discovered = discover_endpoints(http_client, server_url, oauth_config, cancel)
            .await
            .map_err(OAuthRefreshOutcome::Other)?;
        (
            discovered.metadata.token_endpoint,
            discovered.allow_loopback_http,
        )
    };

    match refresh_access_token(
        http_client,
        &token_endpoint,
        &refresh_token,
        &client_id,
        client_secret.as_deref(),
        allow_loopback_http,
        cancel,
    )
    .await
    {
        Ok(new_token) => {
            let merged = StoredToken {
                access_token: new_token.access_token,
                refresh_token: new_token.refresh_token.or(Some(refresh_token)),
                expires_at: new_token.expires_at,
                ttl_secs: new_token.ttl_secs,
                client_id: Some(client_id),
                client_secret: current.client_secret,
                token_endpoint: Some(token_endpoint),
                scopes: new_token.scopes.or(current.scopes),
            };
            guard.set(store_key, merged.clone())?;
            Ok(merged)
        }
        Err(OAuthError::InvalidGrant) => {
            _ = guard.remove(&store_key)?;
            Err(OAuthRefreshOutcome::AuthRequired)
        }
        Err(err) => Err(OAuthRefreshOutcome::Other(err)),
    }
}

enum OAuthRefreshOutcome {
    AuthRequired,
    Other(OAuthError),
}

impl From<TokenStoreError> for OAuthRefreshOutcome {
    fn from(err: TokenStoreError) -> Self {
        Self::Other(OAuthError::TokenStore(err))
    }
}

pub(super) fn needs_refresh(token: &StoredToken, now: i64) -> bool {
    let Some(expires_at) = token.expires_at else {
        return false;
    };
    if token.refresh_token.is_none() {
        return expires_at <= now;
    }
    let window = proactive_refresh_window_secs(token.ttl_secs);
    expires_at <= now.saturating_add(window)
}

fn proactive_refresh_window_secs(ttl_secs: Option<u64>) -> i64 {
    match ttl_secs.and_then(|secs| i64::try_from(secs).ok()) {
        Some(ttl) if ttl > 0 => (ttl / 2).clamp(
            MIN_PROACTIVE_REFRESH_WINDOW_SECS,
            MAX_PROACTIVE_REFRESH_WINDOW_SECS,
        ),
        _ => MAX_PROACTIVE_REFRESH_WINDOW_SECS,
    }
}
