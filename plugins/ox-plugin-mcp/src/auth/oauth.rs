//! OAuth 2.1 + PKCE discovery, Dynamic Client Registration, loopback callback, and silent refresh.

mod discovery;
mod provider;
mod token;

use std::time::Duration;

use ox_oauth::StoreError;
use ox_oauth::callback::{CallbackError, LoopbackCallbackListener};
use ox_oauth::pkce::{RandomError, generate_pkce_pair, generate_random_token};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use self::discovery::{
    DiscoveredEndpoints, discover_endpoints, register_client, validate_oauth_endpoint_url,
};
pub(crate) use self::provider::OAuthTokenProvider;
use self::token::{AuthCodeExchange, exchange_authorization_code};
use super::token_store::{
    NoStateDirError, StoredToken, TokenStore, normalize_resource_url, token_store_key,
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
    #[error(transparent)]
    Random(#[from] RandomError),
    /// Loopback callback server failed to bind or serve.
    #[error("OAuth loopback callback error: {0}")]
    Callback(String),
    /// Authorization server returned an error in the callback query string.
    #[error("OAuth authorization denied: {0}")]
    AuthorizationDenied(String),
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
    /// Could not determine a state directory for persisting tokens.
    #[error(transparent)]
    NoStateDir(#[from] NoStateDirError),
    /// Persistent token store operation failed.
    #[error(transparent)]
    TokenStore(#[from] StoreError),
}

impl From<CallbackError> for OAuthError {
    fn from(err: CallbackError) -> Self {
        match err {
            CallbackError::AddrInUse { addr } => {
                Self::Callback(format!("OAuth callback address `{addr}` is already in use"))
            }
            CallbackError::Server(msg) => Self::Callback(msg),
            CallbackError::AuthorizationDenied(msg) => Self::AuthorizationDenied(msg),
            CallbackError::Timeout { timeout_secs } => Self::Timeout { timeout_secs },
            CallbackError::Cancelled => Self::Cancelled,
        }
    }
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

    let listener = LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback")?;
    let port = listener.port();
    let callback_path = listener.callback_path();
    let redirect_uri = format!("http://127.0.0.1:{port}{callback_path}");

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

    let code = listener
        .wait_for_code(&state, callback_timeout, cancel)
        .await?;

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
    token_store.save(&store_key, stored.clone(), cancel).await?;
    Ok(stored)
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
    _ = tokio::spawn(async move {
        if let Err(err) = ox_sys::process::open_in_browser(&url).await {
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

#[cfg(test)]
mod tests;
