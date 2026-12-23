//! OAuth 2.1 + PKCE discovery, Dynamic Client Registration, loopback callback, and silent refresh.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::token_store::{
    StoredToken, TokenStore, TokenStoreError, normalize_resource_url, token_store_key,
};
use crate::config::OAuthConfig;
use crate::mcp::{McpError, auth_required_message, read_secret_file};

const MAX_CALLBACK_HEADER_BYTES: usize = 8 * 1024;
const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 60;
const MIN_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 1;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors returned during OAuth 2.1 discovery, registration, authorization, or token exchange.
#[derive(Debug, Error)]
pub(crate) enum OAuthError {
    /// Endpoint URL violated the HTTPS-only (except loopback) transport policy or failed to parse.
    #[error("invalid OAuth {label} URL: {reason}")]
    InvalidUrl {
        /// Human-readable endpoint label.
        label: &'static str,
        /// Validation failure detail.
        reason: String,
    },
    /// HTTP request to an OAuth discovery, registration, or token endpoint failed.
    #[error("OAuth HTTP request failed: {0}")]
    Http(String),
    /// Authorization server metadata discovery failed.
    #[error("OAuth metadata discovery failed: {0}")]
    Discovery(String),
    /// Dynamic client registration failed or is unavailable when `client_id` is omitted.
    #[error("OAuth dynamic client registration failed: {0}")]
    Registration(String),
    /// Cryptographic random generation failed.
    #[error("failed to generate cryptographic random bytes: {0}")]
    Random(String),
    /// Loopback callback server failed to bind or serve.
    #[error("OAuth loopback callback error: {0}")]
    Callback(String),
    /// Authorization server returned an error in the callback query string.
    #[error("OAuth authorization denied: {0}")]
    AuthorizationDenied(String),
    /// Callback `state` parameter did not match the generated CSRF token.
    #[error("OAuth callback state mismatch (possible CSRF)")]
    StateMismatch,
    /// Loopback callback timed out waiting for user authorization.
    #[error("OAuth authorization timed out after {timeout_secs}s")]
    Timeout {
        /// Timeout in seconds.
        timeout_secs: u64,
    },
    /// Operation was cancelled before completion.
    #[error("OAuth authorization cancelled")]
    Cancelled,
    /// Refresh token was rejected with `invalid_grant` and must be discarded.
    #[error("OAuth refresh token rejected (invalid_grant)")]
    InvalidGrant,
    /// Token endpoint returned an error or malformed payload.
    #[error("OAuth token exchange failed: {0}")]
    TokenExchange(String),
    /// Failed to read a configured `client_secret_file`.
    #[error("failed to read OAuth client_secret_file: {0}")]
    SecretFile(String),
    /// Persistent token store operation failed.
    #[error(transparent)]
    TokenStore(#[from] TokenStoreError),
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Option<Vec<String>>,
}

/// Discovered RFC 8414 / OIDC authorization server metadata.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuthorizationServerMetadata {
    #[expect(dead_code, reason = "deserialized for RFC 8414 completeness")]
    pub(crate) issuer: Option<String>,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    pub(crate) registration_endpoint: Option<String>,
    pub(crate) code_challenge_methods_supported: Option<Vec<String>>,
    pub(crate) scopes_supported: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct DynamicClientRegistrationRequest<'a> {
    client_name: &'a str,
    redirect_uris: [&'a str; 1],
    grant_types: [&'a str; 2],
    response_types: [&'a str; 1],
    token_endpoint_auth_method: &'a str,
}

#[derive(Deserialize)]
struct DynamicClientRegistrationResponse {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

struct ParsedTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
    scopes: Option<Vec<String>>,
}

/// Validated PKCE challenge pair (`S256`).
#[derive(Clone)]
pub(crate) struct PkcePair {
    pub(crate) verifier: String,
    pub(crate) challenge: String,
}

/// Cached in-process token state paired with a monotonic generation counter for single-flight 401
/// refresh deduplication.
#[derive(Default)]
struct OAuthMemoryState {
    token: Option<StoredToken>,
    /// Lifetime in seconds observed when `token` was acquired, used to compute the proactive
    /// refresh window `min(60s, ttl/2)`.
    ttl_secs: Option<i64>,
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
                && !needs_refresh(token, guard.ttl_secs, now)
            {
                return Ok((token.access_token.clone(), guard.generation));
            }
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let now = unix_now_secs();
        {
            let guard = self.state.lock().await;
            if let Some(token) = &guard.token
                && !needs_refresh(token, guard.ttl_secs, now)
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

        let _refresh_guard = self.refresh_lock.lock().await;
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

        let refresh_outcome: Result<(StoredToken, Option<i64>), OAuthRefreshOutcome> = self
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
            .await
            .map_err(|err| McpError::AuthCommand {
                reason: err.to_string(),
            })?;

        match refresh_outcome {
            Ok((token, ttl_secs)) => {
                let mut state = self.state.lock().await;
                let access = token.access_token.clone();
                state.token = Some(token);
                state.ttl_secs = ttl_secs;
                state.generation = state.generation.saturating_add(1);
                Ok((access, state.generation))
            }
            Err(OAuthRefreshOutcome::AuthRequired) => {
                let mut state = self.state.lock().await;
                state.token = None;
                state.ttl_secs = None;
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
    guard: super::token_store::TokenStoreGuard,
    store_key: String,
    server_url: &str,
    oauth_config: &OAuthConfig,
    http_client: &reqwest::Client,
    rejected: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Result<(StoredToken, Option<i64>), OAuthRefreshOutcome>, TokenStoreError> {
    let Some(current) = guard.get(&store_key)? else {
        return Ok(Err(OAuthRefreshOutcome::AuthRequired));
    };

    let now = unix_now_secs();
    let is_rejected = rejected.is_some_and(|bad| current.access_token == bad);

    // Another `ox` process may have already rotated the token while we waited for the
    // cross-process lock; adopt it without double-spending the refresh token.
    if !is_rejected && !needs_refresh(&current, None, now) {
        let ttl = current.expires_at.map(|exp| (exp - now).max(1));
        return Ok(Ok((current, ttl)));
    }

    let Some(refresh_token) = current.refresh_token.clone() else {
        _ = guard.remove(&store_key)?;
        return Ok(Err(OAuthRefreshOutcome::AuthRequired));
    };

    let client_id = oauth_config
        .client_id
        .clone()
        .or_else(|| current.client_id.clone());
    let Some(client_id) = client_id else {
        _ = guard.remove(&store_key)?;
        return Ok(Err(OAuthRefreshOutcome::AuthRequired));
    };

    let client_secret = match resolve_client_secret(oauth_config, &current).await {
        Ok(secret) => secret,
        Err(err) => return Ok(Err(OAuthRefreshOutcome::Other(err))),
    };

    let token_endpoint = match current.token_endpoint.clone() {
        Some(ep) => ep,
        None => match discover_endpoints(http_client, server_url, oauth_config, None, cancel).await
        {
            Ok(meta) => meta.token_endpoint,
            Err(err) => return Ok(Err(OAuthRefreshOutcome::Other(err))),
        },
    };

    match refresh_access_token(
        http_client,
        &token_endpoint,
        &refresh_token,
        &client_id,
        client_secret.as_deref(),
        cancel,
    )
    .await
    {
        Ok((new_token, ttl)) => {
            let merged = StoredToken {
                access_token: new_token.access_token,
                refresh_token: new_token.refresh_token.or(Some(refresh_token)),
                expires_at: new_token.expires_at,
                client_id: Some(client_id),
                client_secret: current.client_secret,
                token_endpoint: Some(token_endpoint),
                scopes: new_token.scopes.or(current.scopes),
            };
            guard.set(store_key, merged.clone())?;
            Ok(Ok((merged, ttl)))
        }
        Err(OAuthError::InvalidGrant) => {
            _ = guard.remove(&store_key)?;
            Ok(Err(OAuthRefreshOutcome::AuthRequired))
        }
        Err(err) => Ok(Err(OAuthRefreshOutcome::Other(err))),
    }
}

enum OAuthRefreshOutcome {
    AuthRequired,
    Other(OAuthError),
}

/// Runs the interactive OAuth 2.1 + PKCE authorization code flow and persists the resulting token
/// to `token_store`.
pub(crate) async fn run_interactive_auth(
    server_url: &str,
    oauth_config: &OAuthConfig,
    http_client: &reqwest::Client,
    token_store: &TokenStore,
    cancel: &CancellationToken,
) -> Result<StoredToken, OAuthError> {
    run_interactive_auth_with_options(
        server_url,
        oauth_config,
        http_client,
        token_store,
        DEFAULT_CALLBACK_TIMEOUT,
        cancel,
        open_browser_best_effort,
    )
    .await
}

/// Interactive OAuth 2.1 + PKCE flow parameterized by callback timeout and browser-open hook
/// (for deterministic offline tests).
pub(crate) async fn run_interactive_auth_with_options<F>(
    server_url: &str,
    oauth_config: &OAuthConfig,
    http_client: &reqwest::Client,
    token_store: &TokenStore,
    callback_timeout: Duration,
    cancel: &CancellationToken,
    on_authorize_url: F,
) -> Result<StoredToken, OAuthError>
where
    F: FnOnce(&str),
{
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let _validated_server = validate_oauth_endpoint_url(server_url, "server")?;
    let metadata = discover_endpoints(http_client, server_url, oauth_config, None, cancel).await?;

    if let Some(methods) = &metadata.code_challenge_methods_supported
        && !methods.iter().any(|m| m == "S256")
    {
        return Err(OAuthError::Discovery(
            "authorization server does not advertise PKCE S256 support".to_owned(),
        ));
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|err| OAuthError::Callback(format!("failed to bind loopback listener: {err}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| OAuthError::Callback(format!("failed to read loopback address: {err}")))?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", local_addr.port());

    let (client_id, registered_secret) = if let Some(id) = &oauth_config.client_id {
        (id.clone(), None)
    } else {
        let reg_endpoint = metadata.registration_endpoint.as_deref().ok_or_else(|| {
            OAuthError::Registration(
                "no `oauth.client_id` configured and authorization server does not advertise `registration_endpoint`"
                    .to_owned(),
            )
        })?;
        let reg = register_client(http_client, reg_endpoint, &redirect_uri, cancel).await?;
        (reg.client_id, reg.client_secret)
    };

    let client_secret = resolve_configured_client_secret(oauth_config)
        .await?
        .or_else(|| registered_secret.clone());

    let pkce = generate_pkce_pair()?;
    let state = generate_random_token()?;

    let mut scopes = oauth_config.scopes.clone();
    if scopes.is_empty()
        && let Some(supported) = &metadata.scopes_supported
    {
        scopes.clone_from(supported);
    }

    let auth_url = build_authorization_url(
        &metadata.authorization_endpoint,
        &client_id,
        &redirect_uri,
        &pkce.challenge,
        &state,
        &scopes,
        &normalize_resource_url(server_url),
    )?;

    on_authorize_url(auth_url.as_str());

    let code = wait_for_callback(listener, &state, callback_timeout, cancel).await?;

    let (token_resp, _ttl) = exchange_authorization_code(
        http_client,
        &metadata.token_endpoint,
        &code,
        &redirect_uri,
        &client_id,
        client_secret.as_deref(),
        &pkce.verifier,
        cancel,
    )
    .await?;

    let stored = StoredToken {
        access_token: token_resp.access_token,
        refresh_token: token_resp.refresh_token,
        expires_at: token_resp.expires_at,
        client_id: Some(client_id),
        client_secret: registered_secret,
        token_endpoint: Some(metadata.token_endpoint),
        scopes: token_resp
            .scopes
            .or_else(|| (!scopes.is_empty()).then_some(scopes)),
    };

    let store_key = token_store_key(server_url, oauth_config.client_id.as_deref());
    token_store.save(&store_key, stored.clone()).await?;
    Ok(stored)
}

/// Validates that `raw` is a syntactically valid `https://` URL or a loopback `http://` URL
/// (`localhost`, `127.0.0.1`, `[::1]`).
pub(crate) fn validate_oauth_endpoint_url(
    raw: &str,
    label: &'static str,
) -> Result<reqwest::Url, OAuthError> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|err| OAuthError::InvalidUrl {
        label,
        reason: err.to_string(),
    })?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_url(&url) => Ok(url),
        "http" => Err(OAuthError::InvalidUrl {
            label,
            reason: "plain HTTP is only permitted for loopback hosts (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        }),
        other => Err(OAuthError::InvalidUrl {
            label,
            reason: format!("unsupported URL scheme `{other}`"),
        }),
    }
}

fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

/// Generates a 32-byte CSPRNG PKCE `S256` verifier and challenge pair.
pub(crate) fn generate_pkce_pair() -> Result<PkcePair, OAuthError> {
    let verifier = generate_random_token()?;
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    Ok(PkcePair {
        verifier,
        challenge,
    })
}

fn generate_random_token() -> Result<String, OAuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| OAuthError::Random(err.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn discover_endpoints(
    http_client: &reqwest::Client,
    server_url: &str,
    oauth_config: &OAuthConfig,
    www_authenticate: Option<&str>,
    cancel: &CancellationToken,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let mut prm_scopes = None;
    let issuer = if let Some(explicit) = &oauth_config.authorization_server {
        validate_oauth_endpoint_url(explicit, "authorization_server")?;
        explicit.clone()
    } else if let Some(prm) =
        discover_protected_resource(http_client, server_url, www_authenticate, cancel).await?
    {
        prm_scopes = prm.scopes_supported;
        if let Some(first_as) = prm.authorization_servers.into_iter().next() {
            validate_oauth_endpoint_url(&first_as, "authorization_server")?;
            first_as
        } else {
            origin_string(server_url)?
        }
    } else {
        origin_string(server_url)?
    };

    let mut metadata = discover_authorization_server(http_client, &issuer, cancel).await?;
    if metadata.scopes_supported.is_none() {
        metadata.scopes_supported = prm_scopes;
    }
    Ok(metadata)
}

async fn discover_protected_resource(
    http_client: &reqwest::Client,
    server_url: &str,
    www_authenticate: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Option<ProtectedResourceMetadata>, OAuthError> {
    let mut candidates = Vec::new();
    if let Some(header) = www_authenticate
        && let Some(meta_url) = extract_resource_metadata_url(header)
    {
        validate_oauth_endpoint_url(&meta_url, "resource_metadata")?;
        candidates.push(meta_url);
    }

    let parsed = validate_oauth_endpoint_url(server_url, "server")?;
    let origin = parsed.origin().ascii_serialization();
    let trimmed_path = parsed.path().trim_end_matches('/');
    if !trimmed_path.is_empty() && trimmed_path != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{trimmed_path}"
        ));
    }
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));

    for url in candidates {
        if let Some(meta) =
            fetch_json_optional::<ProtectedResourceMetadata>(http_client, &url, cancel).await?
        {
            return Ok(Some(meta));
        }
    }
    Ok(None)
}

async fn discover_authorization_server(
    http_client: &reqwest::Client,
    issuer: &str,
    cancel: &CancellationToken,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let parsed = validate_oauth_endpoint_url(issuer, "authorization_server")?;
    let origin = parsed.origin().ascii_serialization();
    let trimmed_path = parsed.path().trim_end_matches('/');

    let mut candidates = Vec::new();
    if !trimmed_path.is_empty() && trimmed_path != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-authorization-server{trimmed_path}"
        ));
        candidates.push(format!(
            "{origin}/.well-known/openid-configuration{trimmed_path}"
        ));
        candidates.push(format!(
            "{origin}{trimmed_path}/.well-known/openid-configuration"
        ));
    } else {
        candidates.push(format!("{origin}/.well-known/oauth-authorization-server"));
        candidates.push(format!("{origin}/.well-known/openid-configuration"));
    }

    for url in &candidates {
        if let Some(meta) =
            fetch_json_optional::<AuthorizationServerMetadata>(http_client, url, cancel).await?
        {
            validate_oauth_endpoint_url(&meta.authorization_endpoint, "authorization_endpoint")?;
            validate_oauth_endpoint_url(&meta.token_endpoint, "token_endpoint")?;
            if let Some(reg) = &meta.registration_endpoint {
                validate_oauth_endpoint_url(reg, "registration_endpoint")?;
            }
            return Ok(meta);
        }
    }

    Err(OAuthError::Discovery(format!(
        "no authorization server metadata found for issuer `{issuer}`"
    )))
}

async fn fetch_json_optional<T: for<'de> Deserialize<'de>>(
    http_client: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<Option<T>, OAuthError> {
    let response =
        send_with_cancel(http_client.get(url).timeout(OAUTH_HTTP_TIMEOUT), cancel).await?;

    if !response.status().is_success() {
        return Ok(None);
    }

    let parsed = response.json::<T>().await.map_err(|err| {
        OAuthError::Discovery(format!("invalid metadata JSON from `{url}`: {err}"))
    })?;
    Ok(Some(parsed))
}

async fn register_client(
    http_client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
    cancel: &CancellationToken,
) -> Result<DynamicClientRegistrationResponse, OAuthError> {
    validate_oauth_endpoint_url(registration_endpoint, "registration_endpoint")?;
    let payload = DynamicClientRegistrationRequest {
        client_name: "oxide-code",
        redirect_uris: [redirect_uri],
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
        token_endpoint_auth_method: "none",
    };

    let response = send_with_cancel(
        http_client
            .post(registration_endpoint)
            .timeout(OAUTH_HTTP_TIMEOUT)
            .json(&payload),
        cancel,
    )
    .await?;

    let status = response.status();
    if !status.is_success() {
        return Err(OAuthError::Registration(format!(
            "registration endpoint returned HTTP {}",
            status.as_u16()
        )));
    }

    let reg: DynamicClientRegistrationResponse = response
        .json()
        .await
        .map_err(|err| OAuthError::Registration(format!("invalid registration JSON: {err}")))?;
    if reg.client_id.trim().is_empty() {
        return Err(OAuthError::Registration(
            "registration response contained an empty client_id".to_owned(),
        ));
    }
    Ok(reg)
}

#[expect(
    clippy::too_many_arguments,
    reason = "OAuth 2.1 authorization code exchange parameters are distinct protocol fields"
)]
async fn exchange_authorization_code(
    http_client: &reqwest::Client,
    token_endpoint: &str,
    code: &str,
    redirect_uri: &str,
    client_id: &str,
    client_secret: Option<&str>,
    code_verifier: &str,
    cancel: &CancellationToken,
) -> Result<(ParsedTokenResponse, Option<i64>), OAuthError> {
    validate_oauth_endpoint_url(token_endpoint, "token_endpoint")?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", code_verifier),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    post_token_endpoint(http_client, token_endpoint, &form, cancel).await
}

async fn refresh_access_token(
    http_client: &reqwest::Client,
    token_endpoint: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(ParsedTokenResponse, Option<i64>), OAuthError> {
    validate_oauth_endpoint_url(token_endpoint, "token_endpoint")?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    post_token_endpoint(http_client, token_endpoint, &form, cancel).await
}

async fn post_token_endpoint(
    http_client: &reqwest::Client,
    token_endpoint: &str,
    form: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<(ParsedTokenResponse, Option<i64>), OAuthError> {
    let encoded_body = encode_form_urlencoded(form);
    let response = send_with_cancel(
        http_client
            .post(token_endpoint)
            .timeout(OAUTH_HTTP_TIMEOUT)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encoded_body),
        cancel,
    )
    .await?;

    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|err| OAuthError::TokenExchange(err.to_string()))?;

    if !status.is_success() {
        if let Ok(err_resp) = serde_json::from_slice::<TokenEndpointErrorResponse>(&body) {
            if err_resp.error.as_deref() == Some("invalid_grant") {
                return Err(OAuthError::InvalidGrant);
            }
            if let Some(code) = err_resp.error {
                let detail = match err_resp.error_description {
                    Some(desc) if !desc.trim().is_empty() => format!("{code}: {desc}"),
                    _ => code,
                };
                return Err(OAuthError::TokenExchange(detail));
            }
        }
        return Err(OAuthError::TokenExchange(format!(
            "token endpoint returned HTTP {}",
            status.as_u16()
        )));
    }

    let raw: TokenEndpointResponse = serde_json::from_slice(&body)
        .map_err(|err| OAuthError::TokenExchange(format!("invalid token response JSON: {err}")))?;
    if raw.access_token.trim().is_empty() {
        return Err(OAuthError::TokenExchange(
            "token endpoint returned an empty access_token".to_owned(),
        ));
    }

    let now = unix_now_secs();
    let ttl_secs = raw
        .expires_in
        .and_then(|secs| i64::try_from(secs).ok())
        .filter(|&secs| secs > 0);
    let expires_at = ttl_secs.map(|ttl| now.saturating_add(ttl));
    let scopes = raw.scope.map(|s| {
        s.split_whitespace()
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });

    Ok((
        ParsedTokenResponse {
            access_token: raw.access_token,
            refresh_token: raw.refresh_token.filter(|t| !t.trim().is_empty()),
            expires_at,
            scopes,
        },
        ttl_secs,
    ))
}

fn encode_form_urlencoded(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://localhost").expect("static URL is valid");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or_default().to_owned()
}

async fn send_with_cancel(
    builder: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, OAuthError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(OAuthError::Cancelled),
        res = builder.send() => res.map_err(|err| OAuthError::Http(err.to_string())),
    }
}

fn build_authorization_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    scopes: &[String],
    resource: &str,
) -> Result<reqwest::Url, OAuthError> {
    let mut url = validate_oauth_endpoint_url(authorization_endpoint, "authorization_endpoint")?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("code_challenge", code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", state);
        pairs.append_pair("resource", resource);
        if !scopes.is_empty() {
            pairs.append_pair("scope", &scopes.join(" "));
        }
    }
    Ok(url)
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }

        let accept_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            res = tokio::time::timeout(remaining, listener.accept()) => match res {
                Ok(inner) => inner,
                Err(_) => return Err(OAuthError::Timeout {
                    timeout_secs: timeout.as_secs(),
                }),
            },
        };

        let (mut stream, _) =
            accept_res.map_err(|err| OAuthError::Callback(format!("accept failed: {err}")))?;

        match handle_callback_connection(&mut stream, expected_state).await? {
            CallbackOutcome::Ignore => {}
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

enum CallbackOutcome {
    Ignore,
    Code(String),
}

async fn handle_callback_connection(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Result<CallbackOutcome, OAuthError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|err| OAuthError::Callback(format!("read failed: {err}")))?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_CALLBACK_HEADER_BYTES {
            write_http_response(
                stream,
                "431 Request Header Fields Too Large",
                "Headers too large.",
            )
            .await;
            return Err(OAuthError::Callback(
                "callback request headers exceeded 8 KiB limit".to_owned(),
            ));
        }
    }

    let request_str = String::from_utf8_lossy(&buf);
    let Some(first_line) = request_str.lines().next() else {
        write_http_response(stream, "400 Bad Request", "Malformed HTTP request.").await;
        return Ok(CallbackOutcome::Ignore);
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        write_http_response(stream, "405 Method Not Allowed", "Method not allowed.").await;
        return Ok(CallbackOutcome::Ignore);
    }

    let Ok(parsed) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        write_http_response(stream, "400 Bad Request", "Invalid callback URL.").await;
        return Ok(CallbackOutcome::Ignore);
    };

    if parsed.path() != "/callback" {
        write_http_response(stream, "404 Not Found", "Not found.").await;
        return Ok(CallbackOutcome::Ignore);
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            _ => {}
        }
    }

    if let Some(err_code) = error {
        let detail = match error_description {
            Some(desc) if !desc.trim().is_empty() => format!("{err_code}: {desc}"),
            _ => err_code,
        };
        write_http_response(
            stream,
            "400 Bad Request",
            "Authorization failed. You can close this window.",
        )
        .await;
        return Err(OAuthError::AuthorizationDenied(detail));
    }

    let Some(received_state) = state else {
        write_http_response(stream, "400 Bad Request", "Missing state parameter.").await;
        return Err(OAuthError::StateMismatch);
    };
    if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
        write_http_response(stream, "400 Bad Request", "Invalid state parameter.").await;
        return Err(OAuthError::StateMismatch);
    }

    let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
        write_http_response(stream, "400 Bad Request", "Missing authorization code.").await;
        return Err(OAuthError::Callback(
            "callback did not include an authorization code".to_owned(),
        ));
    };

    write_http_response(
        stream,
        "200 OK",
        "Authentication complete. You can close this window.",
    )
    .await;
    Ok(CallbackOutcome::Code(auth_code))
}

async fn write_http_response(stream: &mut TcpStream, status: &str, body_text: &str) {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>oxide-code</title></head><body><p>{body_text}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    _ = stream.write_all(response.as_bytes()).await;
    _ = stream.shutdown().await;
}

fn open_browser_best_effort(url: &str) {
    #[cfg(target_os = "macos")]
    let launcher = "open";
    #[cfg(not(target_os = "macos"))]
    let launcher = "xdg-open";

    // ast-grep-ignore: ox-no-std-command
    let result = std::process::Command::new(launcher)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(err) = result {
        tracing::debug!(
            launcher,
            error = %err,
            "failed to open browser for OAuth authorization"
        );
    }
}

async fn resolve_configured_client_secret(
    oauth_config: &OAuthConfig,
) -> Result<Option<String>, OAuthError> {
    if let Some(secret) = &oauth_config.client_secret {
        return Ok(Some(secret.clone()));
    }
    if let Some(path) = &oauth_config.client_secret_file {
        let secret = read_secret_file("oauth.client_secret_file", path)
            .await
            .map_err(|err| OAuthError::SecretFile(err.to_string()))?;
        return Ok(Some(secret));
    }
    Ok(None)
}

async fn resolve_client_secret(
    oauth_config: &OAuthConfig,
    stored: &StoredToken,
) -> Result<Option<String>, OAuthError> {
    if let Some(configured) = resolve_configured_client_secret(oauth_config).await? {
        return Ok(Some(configured));
    }
    Ok(stored.client_secret.clone())
}

fn extract_resource_metadata_url(www_authenticate: &str) -> Option<String> {
    let marker = "resource_metadata=";
    let pos = www_authenticate.find(marker)?;
    let rest = www_authenticate[pos + marker.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(quoted[..end].to_owned())
    } else {
        let end = rest
            .find(|c: char| c == ',' || c.is_whitespace())
            .unwrap_or(rest.len());
        let value = &rest[..end];
        (!value.is_empty()).then(|| value.to_owned())
    }
}

fn origin_string(raw: &str) -> Result<String, OAuthError> {
    let parsed = validate_oauth_endpoint_url(raw, "server")?;
    Ok(parsed.origin().ascii_serialization())
}

fn needs_refresh(token: &StoredToken, ttl_secs: Option<i64>, now: i64) -> bool {
    let Some(expires_at) = token.expires_at else {
        return false;
    };
    let window = proactive_refresh_window_secs(ttl_secs);
    expires_at <= now.saturating_add(window)
}

fn proactive_refresh_window_secs(ttl_secs: Option<i64>) -> i64 {
    match ttl_secs {
        Some(ttl) if ttl > 0 => (ttl / 2).clamp(
            MIN_PROACTIVE_REFRESH_WINDOW_SECS,
            MAX_PROACTIVE_REFRESH_WINDOW_SECS,
        ),
        _ => MAX_PROACTIVE_REFRESH_WINDOW_SECS,
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        OAuthError, OAuthTokenProvider, constant_time_eq, generate_pkce_pair,
        run_interactive_auth_with_options, validate_oauth_endpoint_url,
    };
    use crate::auth::token_store::{StoredToken, TokenStore, token_store_key};
    use crate::config::OAuthConfig;
    use crate::mcp::McpError;

    #[test]
    fn validate_oauth_endpoint_url_enforces_https_except_loopback() {
        assert!(validate_oauth_endpoint_url("https://auth.example.com/authorize", "auth").is_ok());
        assert!(validate_oauth_endpoint_url("http://127.0.0.1:8080/token", "token").is_ok());
        assert!(validate_oauth_endpoint_url("http://localhost:3000/token", "token").is_ok());
        assert!(validate_oauth_endpoint_url("http://[::1]:3000/token", "token").is_ok());

        let err = validate_oauth_endpoint_url("http://auth.example.com/token", "token")
            .expect_err("non-loopback http must be rejected");
        assert!(matches!(err, OAuthError::InvalidUrl { .. }));

        let err = validate_oauth_endpoint_url("javascript:alert(1)", "auth")
            .expect_err("non-http scheme must be rejected");
        assert!(matches!(err, OAuthError::InvalidUrl { .. }));
    }

    #[test]
    fn pkce_and_constant_time_eq_work_as_expected() {
        let pair = generate_pkce_pair().expect("pkce");
        assert_eq!(pair.verifier.len(), 43);
        assert_eq!(pair.challenge.len(), 43);
        assert_ne!(pair.verifier, pair.challenge);

        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[tokio::test]
    async fn interactive_auth_discovers_registers_validates_pkce_and_ignores_favicon() {
        let server = MockServer::start().await;
        let uri = server.uri();

        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-protected-resource/mcp"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "authorization_servers": [uri],
                "scopes_supported": ["mcp:read"]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": uri,
                "authorization_endpoint": format!("{uri}/authorize"),
                "token_endpoint": format!("{uri}/token"),
                "registration_endpoint": format!("{uri}/register"),
                "code_challenge_methods_supported": ["S256"]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "client_id": "dcr-client-123"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("client_id=dcr-client-123"))
            .and(body_string_contains("code=auth-code-xyz"))
            .and(body_string_contains("code_verifier="))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access-token",
                "refresh_token": "fresh-refresh-token",
                "expires_in": 3600,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store = TokenStore::new(dir.path().join("tokens.json"));
        let client = reqwest::Client::new();
        let mcp_url = format!("{uri}/mcp");

        let (auth_url_tx, auth_url_rx) = tokio::sync::oneshot::channel::<String>();
        let callback_client = client.clone();
        let driver = tokio::spawn(async move {
            let auth_url = auth_url_rx.await.expect("receive auth url");
            let parsed = reqwest::Url::parse(&auth_url).expect("parse auth url");
            let mut redirect_uri = None;
            let mut state = None;
            for (k, v) in parsed.query_pairs() {
                if k == "redirect_uri" {
                    redirect_uri = Some(v.into_owned());
                } else if k == "state" {
                    state = Some(v.into_owned());
                }
            }
            let redirect_uri = redirect_uri.expect("redirect_uri");
            let state = state.expect("state");

            // Browser favicon probe must be ignored with 404 without aborting the flow.
            let favicon_url = redirect_uri.replace("/callback", "/favicon.ico");
            let fav_resp = callback_client
                .get(&favicon_url)
                .send()
                .await
                .expect("favicon request");
            assert_eq!(fav_resp.status().as_u16(), 404);

            // Real callback with matching state succeeds.
            let cb_resp = callback_client
                .get(format!("{redirect_uri}?code=auth-code-xyz&state={state}"))
                .send()
                .await
                .expect("callback request");
            assert_eq!(cb_resp.status().as_u16(), 200);
        });

        let stored = run_interactive_auth_with_options(
            &mcp_url,
            &OAuthConfig::default(),
            &client,
            &store,
            Duration::from_secs(10),
            &CancellationToken::new(),
            |url| {
                _ = auth_url_tx.send(url.to_owned());
            },
        )
        .await
        .expect("interactive auth succeeds");

        driver.await.expect("driver");
        assert_eq!(stored.access_token, "fresh-access-token");
        assert_eq!(stored.refresh_token.as_deref(), Some("fresh-refresh-token"));
        assert_eq!(stored.client_id.as_deref(), Some("dcr-client-123"));

        let key = token_store_key(&mcp_url, None);
        let reloaded = store
            .load(&key)
            .await
            .expect("reload")
            .expect("token persisted");
        assert_eq!(reloaded.access_token, "fresh-access-token");
    }

    #[tokio::test]
    async fn interactive_auth_rejects_csrf_state_mismatch() {
        let server = MockServer::start().await;
        let uri = server.uri();

        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": uri,
                "authorization_endpoint": format!("{uri}/authorize"),
                "token_endpoint": format!("{uri}/token")
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store = TokenStore::new(dir.path().join("tokens.json"));
        let client = reqwest::Client::new();
        let oauth_cfg = OAuthConfig {
            client_id: Some("static-client".to_owned()),
            authorization_server: Some(uri.clone()),
            ..OAuthConfig::default()
        };

        let (auth_url_tx, auth_url_rx) = tokio::sync::oneshot::channel::<String>();
        let callback_client = client.clone();
        let driver = tokio::spawn(async move {
            let auth_url = auth_url_rx.await.expect("auth url");
            let parsed = reqwest::Url::parse(&auth_url).expect("parse");
            let redirect_uri = parsed
                .query_pairs()
                .find(|(k, _)| k == "redirect_uri")
                .map(|(_, v)| v.into_owned())
                .expect("redirect_uri");
            let resp = callback_client
                .get(format!("{redirect_uri}?code=abc&state=wrong-csrf-state"))
                .send()
                .await
                .expect("send bad state");
            assert_eq!(resp.status().as_u16(), 400);
        });

        let err = run_interactive_auth_with_options(
            &format!("{uri}/mcp"),
            &oauth_cfg,
            &client,
            &store,
            Duration::from_secs(10),
            &CancellationToken::new(),
            |url| {
                _ = auth_url_tx.send(url.to_owned());
            },
        )
        .await
        .expect_err("mismatched state must fail");
        driver.await.expect("driver");
        assert!(matches!(err, OAuthError::StateMismatch));
    }

    #[tokio::test]
    async fn silent_refresh_serializes_concurrent_refreshers_and_purges_invalid_grant() {
        let server = MockServer::start().await;
        let uri = server.uri();
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&refresh_calls);

        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(move |_req: &wiremock::Request| {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "access_token": "rotated-access-1",
                        "refresh_token": "rotated-refresh-2",
                        "expires_in": 3600
                    }))
                } else {
                    ResponseTemplate::new(400).set_body_json(json!({
                        "error": "invalid_grant",
                        "error_description": "refresh token already consumed"
                    }))
                }
            })
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store = TokenStore::new(dir.path().join("tokens.json"));
        let mcp_url = format!("{uri}/mcp");
        let key = token_store_key(&mcp_url, Some("cid"));

        // Seed an expired token.
        store
            .save(
                &key,
                StoredToken {
                    access_token: "expired-access".to_owned(),
                    refresh_token: Some("initial-refresh".to_owned()),
                    expires_at: Some(1),
                    client_id: Some("cid".to_owned()),
                    client_secret: None,
                    token_endpoint: Some(format!("{uri}/token")),
                    scopes: None,
                },
            )
            .await
            .expect("seed expired token");

        let oauth_cfg = OAuthConfig {
            client_id: Some("cid".to_owned()),
            authorization_server: Some(uri.clone()),
            ..OAuthConfig::default()
        };

        // Two independent providers (simulating two `ox` processes sharing the same token store)
        // race to refresh the same expired token. Only ONE token endpoint call should occur.
        let p1 = Arc::new(OAuthTokenProvider::new(
            "remote",
            &mcp_url,
            oauth_cfg.clone(),
            reqwest::Client::new(),
            store.clone(),
        ));
        let p2 = Arc::new(OAuthTokenProvider::new(
            "remote",
            &mcp_url,
            oauth_cfg.clone(),
            reqwest::Client::new(),
            store.clone(),
        ));

        let cancel = CancellationToken::new();
        let (r1, r2) = tokio::join!(p1.get_token(&cancel), p2.get_token(&cancel));
        assert_eq!(r1.expect("p1").0, "rotated-access-1");
        assert_eq!(r2.expect("p2").0, "rotated-access-1");
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            1,
            "second provider must adopt disk token instead of double-spending refresh token"
        );

        // Now force a 401 refresh; the second mock call returns invalid_grant, which must purge
        // the stale token from disk and surface McpError::AuthRequired.
        let err = p1
            .refresh_after_401(1, &cancel)
            .await
            .expect_err("invalid_grant must require re-auth");
        assert!(matches!(err, McpError::AuthRequired { .. }));
        assert!(
            store.load(&key).await.expect("load").is_none(),
            "stale token must be purged on invalid_grant"
        );
    }
}
