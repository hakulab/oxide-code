//! OAuth 2.1 + PKCE discovery, Dynamic Client Registration, loopback callback, and silent refresh.

mod callback;
mod discovery;
mod provider;
mod token;

use std::net::{Ipv4Addr, TcpListener};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use self::callback::wait_for_callback;
use self::discovery::{
    DiscoveredEndpoints, discover_endpoints, register_client, validate_oauth_endpoint_url,
};
pub(crate) use self::provider::OAuthTokenProvider;
use self::token::{AuthCodeExchange, exchange_authorization_code};
use super::token_store::{
    StoredToken, TokenStore, TokenStoreError, normalize_resource_url, token_store_key,
};
use crate::config::OAuthConfig;
use crate::mcp::read_secret_file;

const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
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

/// Validated PKCE challenge pair (`S256`).
#[derive(Clone)]
struct PkcePair {
    verifier: String,
    challenge: String,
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

    let DiscoveredEndpoints {
        metadata,
        allow_loopback_http,
    } = discover_endpoints(http_client, server_url, oauth_config, cancel).await?;

    if let Some(methods) = &metadata.code_challenge_methods_supported
        && !methods.iter().any(|m| m == "S256")
    {
        return Err(OAuthError::Discovery(
            "authorization server does not advertise PKCE S256 support".to_owned(),
        ));
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|err| OAuthError::Callback(format!("failed to bind loopback listener: {err}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| OAuthError::Callback(format!("failed to read loopback address: {err}")))?;
    let server = tiny_http::Server::from_listener(listener, None)
        .map_err(|err| OAuthError::Callback(format!("failed to start loopback server: {err}")))?;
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
        let reg = register_client(
            http_client,
            reg_endpoint,
            &redirect_uri,
            allow_loopback_http,
            cancel,
        )
        .await?;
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

    let resource = normalize_resource_url(server_url);
    let auth_url = build_authorization_url(&AuthorizationUrlParams {
        authorization_endpoint: &metadata.authorization_endpoint,
        client_id: &client_id,
        redirect_uri: &redirect_uri,
        code_challenge: &pkce.challenge,
        state: &state,
        scopes: &scopes,
        resource: &resource,
        allow_loopback_http,
    })?;

    on_authorize_url(auth_url.as_str());

    let code = wait_for_callback(server, &state, callback_timeout, cancel).await?;

    let token_resp = exchange_authorization_code(
        http_client,
        &AuthCodeExchange {
            token_endpoint: &metadata.token_endpoint,
            code: &code,
            redirect_uri: &redirect_uri,
            client_id: &client_id,
            client_secret: client_secret.as_deref(),
            code_verifier: &pkce.verifier,
            allow_loopback_http,
        },
        cancel,
    )
    .await?;

    let stored = StoredToken {
        access_token: token_resp.access_token,
        refresh_token: token_resp.refresh_token,
        expires_at: token_resp.expires_at,
        ttl_secs: token_resp.ttl_secs,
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

/// Generates a 32-byte CSPRNG PKCE `S256` verifier and challenge pair.
fn generate_pkce_pair() -> Result<PkcePair, OAuthError> {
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

struct AuthorizationUrlParams<'a> {
    authorization_endpoint: &'a str,
    client_id: &'a str,
    redirect_uri: &'a str,
    code_challenge: &'a str,
    state: &'a str,
    scopes: &'a [String],
    resource: &'a str,
    allow_loopback_http: bool,
}

fn build_authorization_url(
    params: &AuthorizationUrlParams<'_>,
) -> Result<reqwest::Url, OAuthError> {
    let mut url = validate_oauth_endpoint_url(
        params.authorization_endpoint,
        "authorization_endpoint",
        params.allow_loopback_http,
    )?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", params.client_id);
        pairs.append_pair("redirect_uri", params.redirect_uri);
        pairs.append_pair("code_challenge", params.code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", params.state);
        pairs.append_pair("resource", params.resource);
        if !params.scopes.is_empty() {
            pairs.append_pair("scope", &params.scopes.join(" "));
        }
    }
    Ok(url)
}

fn open_browser_best_effort(url: &str) {
    let url = url.to_owned();
    _ = tokio::task::spawn_blocking(move || {
        let mut options = webbrowser::BrowserOptions::new();
        _ = options.with_suppress_output(true);
        if let Err(err) =
            webbrowser::open_browser_with_options(webbrowser::Browser::Default, &url, &options)
        {
            tracing::debug!(
                error = %err,
                "failed to open browser for OAuth authorization"
            );
        }
    });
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

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
