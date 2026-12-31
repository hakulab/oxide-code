//! OAuth 2.0 + PKCE (`S256`) loopback authorization, token exchange, and token refresh.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ox_jsonrpc::NotificationSender;
use ox_protocol::plugin::{
    AuthChallengeParams, HOST_METHOD_NOTICE, HostNoticeParams, METHOD_AUTH_CHALLENGE,
    PluginNoticeSeverity,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigError, ORIGINATOR, PluginConfig, validate_endpoint_url};

/// Default OAuth scopes requested from OpenAI.
pub(crate) const OAUTH_SCOPE: &str = "openid profile email offline_access";

/// Default timeout while waiting for the loopback OAuth callback (5 minutes).
pub(crate) const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);

const NOTICE_KEY: &str = "auth-openai";

/// Errors returned during OAuth authorization, device-code polling, or token refresh.
#[derive(Debug, Error)]
pub(crate) enum OAuthError {
    /// Configuration or endpoint URL validation failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// HTTP request to the OAuth issuer failed.
    #[error("OAuth HTTP request failed: {0}")]
    Http(String),
    /// Cryptographic random generation failed.
    #[error("failed to generate cryptographic random bytes: {0}")]
    Random(String),
    /// Configured loopback callback address is already bound by another process.
    #[error("OAuth callback address `{addr}` is already in use")]
    CallbackBindAddrInUse {
        /// Socket address that failed to bind.
        addr: String,
    },
    /// Launching the system web browser failed.
    #[error("failed to open browser for OAuth authorization: {0}")]
    BrowserLaunchFailed(String),
    /// Loopback callback server failed to bind or serve.
    #[error("OAuth loopback callback error: {0}")]
    Callback(String),
    /// Authorization server returned an error in the callback query string.
    #[error("OAuth authorization denied: {0}")]
    AuthorizationDenied(String),
    /// Interactive authorization timed out before completion.
    #[error("OAuth authorization timed out after {timeout_secs}s")]
    Timeout {
        /// Timeout in seconds.
        timeout_secs: u64,
    },
    /// Operation was cancelled via `$/cancelRequest` or shutdown.
    #[error("OAuth authorization cancelled")]
    Cancelled,
    /// Refresh token was rejected (`invalid_grant` or `refresh_token_reused`).
    #[error("OAuth refresh token rejected (invalid_grant)")]
    InvalidGrant,
    /// Token or device-auth endpoint returned an error or malformed payload.
    #[error("OAuth token exchange failed: {0}")]
    TokenExchange(String),
}

/// Emits interactive authentication challenges over `auth/challenge` or falls back to
/// `host/notice` when the host did not advertise `auth/challenge`.
#[derive(Debug, Clone)]
pub(crate) struct ChallengeEmitter {
    notifications: NotificationSender,
    supports_auth_challenge: bool,
}

impl ChallengeEmitter {
    /// Creates an emitter backed by `notifications`.
    pub(crate) const fn new(
        notifications: NotificationSender,
        supports_auth_challenge: bool,
    ) -> Self {
        Self {
            notifications,
            supports_auth_challenge,
        }
    }

    /// Sends `challenge` to the host.
    pub(crate) fn emit(&self, challenge: &AuthChallengeParams) {
        if self.supports_auth_challenge {
            _ = self
                .notifications
                .send_serialize(METHOD_AUTH_CHALLENGE, challenge);
        } else {
            let notice = HostNoticeParams {
                key: NOTICE_KEY.to_owned(),
                message: Some(challenge.message.clone()),
                started_at_ms: None,
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            };
            _ = self
                .notifications
                .send_serialize(HOST_METHOD_NOTICE, &notice);
        }
    }
}

/// Validated PKCE `S256` verifier / challenge pair.
#[derive(Clone)]
pub(crate) struct PkcePair {
    /// High-entropy code verifier.
    pub(crate) verifier: String,
    /// Base64url-encoded SHA-256 digest of [`Self::verifier`].
    pub(crate) challenge: String,
}

/// Parsed response from `POST {issuer}/oauth/token`.
#[derive(Clone)]
pub(crate) struct TokenResponse {
    /// Bearer access token.
    pub(crate) access_token: String,
    /// Optional rotating refresh token.
    pub(crate) refresh_token: Option<String>,
    /// Optional OIDC ID token.
    pub(crate) id_token: Option<String>,
    /// Observed lifetime in seconds.
    pub(crate) ttl_secs: Option<u64>,
    /// Computed Unix epoch expiry timestamp in seconds.
    pub(crate) expires_at: Option<i64>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("ttl_secs", &self.ttl_secs)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct RawOAuthError {
    error: Option<serde_json::Value>,
    error_code: Option<String>,
    code: Option<String>,
    error_description: Option<String>,
}

/// Runs the interactive OAuth 2.0 + PKCE loopback login flow and returns the exchanged tokens.
pub(crate) async fn run_pkce_login<F>(
    config: &PluginConfig,
    http_client: &reqwest::Client,
    no_browser: bool,
    callback_timeout: Duration,
    emitter: &ChallengeEmitter,
    cancel: &CancellationToken,
    open_browser: F,
) -> Result<TokenResponse, OAuthError>
where
    F: FnOnce(&str) -> Result<(), String> + Send + 'static,
{
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let bind_addr = format_host_port(&config.callback_host, config.callback_port);
    let listener = TcpListener::bind(bind_addr.as_str()).map_err(|err| {
        if err.kind() == ErrorKind::AddrInUse {
            OAuthError::CallbackBindAddrInUse {
                addr: bind_addr.clone(),
            }
        } else {
            OAuthError::Callback(format!(
                "failed to bind loopback listener `{bind_addr}`: {err}"
            ))
        }
    })?;
    let local_port = listener
        .local_addr()
        .map_err(|err| OAuthError::Callback(format!("failed to read loopback address: {err}")))?
        .port();
    let server = tiny_http::Server::from_listener(listener, None)
        .map_err(|err| OAuthError::Callback(format!("failed to start loopback server: {err}")))?;

    let redirect_host = format_redirect_host(&config.callback_host);
    let redirect_host_port = format_host_port(redirect_host, local_port);
    let callback_path = &config.callback_path;
    let redirect_uri = format!("http://{redirect_host_port}{callback_path}");

    let pkce = generate_pkce_pair()?;
    let state = generate_random_token()?;
    let auth_url = build_authorize_url(
        config.issuer_base(),
        &config.client_id,
        &redirect_uri,
        &pkce.challenge,
        &state,
    )?;

    if !no_browser {
        let launch_url = auth_url.to_string();
        let launch = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            res = tokio::task::spawn_blocking(move || open_browser(&launch_url)) => res
                .map_err(|err| {
                    OAuthError::BrowserLaunchFailed(format!("browser launch task failed: {err}"))
                })?,
        };
        if let Err(err) = launch {
            return Err(OAuthError::BrowserLaunchFailed(err));
        }
    }

    emitter.emit(&AuthChallengeParams {
        message: format!("Open this URL in your browser to sign in with OpenAI: {auth_url}"),
        verification_url: Some(auth_url.to_string()),
        user_code: None,
        expires_in_secs: Some(callback_timeout.as_secs()),
    });

    let code = wait_for_callback(
        server,
        &config.callback_path,
        &state,
        callback_timeout,
        cancel,
    )
    .await?;

    exchange_authorization_code(
        http_client,
        config.issuer_base(),
        &config.client_id,
        &code,
        &redirect_uri,
        &pkce.verifier,
        cancel,
    )
    .await
}

/// Builds the OpenAI OAuth authorize URL with PKCE `S256` and CSRF `state` parameters.
pub(crate) fn build_authorize_url(
    issuer_base: &str,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> Result<reqwest::Url, OAuthError> {
    let mut url = validate_endpoint_url(&format!("{issuer_base}/oauth/authorize"), "authorize")?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("scope", OAUTH_SCOPE);
        pairs.append_pair("code_challenge", code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", state);
        pairs.append_pair("id_token_add_organizations", "true");
        pairs.append_pair("codex_cli_simplified_flow", "true");
        pairs.append_pair("originator", ORIGINATOR);
    }
    Ok(url)
}

/// Exchanges an authorization `code` and PKCE `code_verifier` at `POST {issuer_base}/oauth/token`.
pub(crate) async fn exchange_authorization_code(
    http_client: &reqwest::Client,
    issuer_base: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    cancel: &CancellationToken,
) -> Result<TokenResponse, OAuthError> {
    let token_url = validate_endpoint_url(&format!("{issuer_base}/oauth/token"), "token")?;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];

    let resp = post_form_urlencoded(http_client, token_url, &form, cancel).await?;
    parse_token_response(resp, cancel).await
}

/// Exchanges a `refresh_token` at `POST {issuer_base}/oauth/token`.
pub(crate) async fn refresh_access_token(
    http_client: &reqwest::Client,
    issuer_base: &str,
    client_id: &str,
    refresh_token: &str,
    cancel: &CancellationToken,
) -> Result<TokenResponse, OAuthError> {
    let token_url = validate_endpoint_url(&format!("{issuer_base}/oauth/token"), "token")?;
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
    ];

    let resp = post_form_urlencoded(http_client, token_url, &form, cancel).await?;
    parse_token_response(resp, cancel).await
}

async fn post_form_urlencoded(
    http_client: &reqwest::Client,
    url: reqwest::Url,
    form: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<reqwest::Response, OAuthError> {
    let mut serializer = reqwest::Url::parse("http://localhost").expect("static URL parses");
    {
        let mut pairs = serializer.query_pairs_mut();
        for &(k, v) in form {
            pairs.append_pair(k, v);
        }
    }
    let body = serializer.query().unwrap_or_default().to_owned();
    send_with_cancel(
        http_client
            .post(url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body),
        cancel,
    )
    .await
}

/// Sends an HTTP request while honoring `cancel`.
pub(crate) async fn send_with_cancel(
    builder: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, OAuthError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(OAuthError::Cancelled),
        res = builder.send() => res.map_err(|err| OAuthError::Http(err.to_string())),
    }
}

/// Reads an HTTP response body as UTF-8 text while honoring `cancel`.
pub(crate) async fn read_text_with_cancel(
    resp: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(OAuthError::Cancelled),
        res = resp.text() => res.map_err(|err| OAuthError::Http(err.to_string())),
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

/// Generates a 32-byte CSPRNG base64url-encoded token.
pub(crate) fn generate_random_token() -> Result<String, OAuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| OAuthError::Random(err.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Compares two byte slices in constant time with respect to their contents.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Returns the current Unix epoch timestamp in seconds.
pub(crate) fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// Opens `url` in the system default web browser with stdout and stderr suppressed.
pub(crate) fn open_browser_url(url: &str) -> Result<(), String> {
    let mut options = webbrowser::BrowserOptions::new();
    _ = options.with_suppress_output(true);
    webbrowser::open_browser_with_options(webbrowser::Browser::Default, url, &options)
        .map_err(|err| err.to_string())
}

async fn parse_token_response(
    resp: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<TokenResponse, OAuthError> {
    let status = resp.status();
    let body = read_text_with_cancel(resp, cancel).await?;

    if !status.is_success() {
        if let Some((err_code, err_desc)) = parse_oauth_error(&body) {
            if is_invalid_grant_code(&err_code) {
                return Err(OAuthError::InvalidGrant);
            }
            let detail =
                err_desc.map_or_else(|| err_code.clone(), |desc| format!("{err_code}: {desc}"));
            return Err(OAuthError::TokenExchange(format!(
                "HTTP {status}: {detail}"
            )));
        }
        return Err(OAuthError::TokenExchange(format!(
            "token endpoint returned HTTP {status}"
        )));
    }

    let raw: RawTokenResponse = serde_json::from_str(&body)
        .map_err(|err| OAuthError::TokenExchange(format!("invalid token response JSON: {err}")))?;
    if raw.access_token.trim().is_empty() {
        return Err(OAuthError::TokenExchange(
            "token response contained an empty `access_token`".to_owned(),
        ));
    }

    let expires_at = raw
        .expires_in
        .map(|secs| unix_now_secs().saturating_add(i64::try_from(secs).unwrap_or(i64::MAX)));
    Ok(TokenResponse {
        access_token: raw.access_token,
        refresh_token: raw.refresh_token.filter(|s| !s.trim().is_empty()),
        id_token: raw.id_token.filter(|s| !s.trim().is_empty()),
        ttl_secs: raw.expires_in,
        expires_at,
    })
}

fn parse_oauth_error(body: &str) -> Option<(String, Option<String>)> {
    let parsed: RawOAuthError = serde_json::from_str(body).ok()?;
    let code = parsed
        .error_code
        .or(parsed.code)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| match &parsed.error {
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(serde_json::Value::Object(map)) => map
                .get("code")
                .or_else(|| map.get("type"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
            _ => None,
        })?;

    let description = parsed
        .error_description
        .filter(|s| !s.trim().is_empty())
        .or_else(|| match &parsed.error {
            Some(serde_json::Value::Object(map)) => map
                .get("message")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
            _ => None,
        });

    Some((code, description))
}

fn is_invalid_grant_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_lowercase().as_str(),
        "invalid_grant"
            | "refresh_token_reused"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
    )
}

enum CallbackOutcome {
    Ignore,
    Code(String),
}

async fn wait_for_callback(
    server: tiny_http::Server,
    callback_path: &str,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let server = Arc::new(server);
    let cancel_server = Arc::clone(&server);
    let cancel_watch = cancel.clone();
    let cancel_guard = tokio::spawn(async move {
        cancel_watch.cancelled().await;
        cancel_server.unblock();
    });

    let callback_path = callback_path.to_owned();
    let expected_state = expected_state.to_owned();
    let cancel_blocking = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        wait_for_callback_blocking(
            &server,
            &callback_path,
            &expected_state,
            timeout,
            &cancel_blocking,
        )
    })
    .await
    .map_err(|err| OAuthError::Callback(format!("callback server task failed: {err}")))?;

    cancel_guard.abort();
    result
}

fn wait_for_callback_blocking(
    server: &tiny_http::Server,
    callback_path: &str,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err(OAuthError::Cancelled);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }

        let request = match server.recv_timeout(remaining) {
            Ok(Some(req)) => req,
            Ok(None) => continue,
            Err(err) => {
                return Err(OAuthError::Callback(format!(
                    "failed to accept callback request: {err}"
                )));
            }
        };

        match handle_callback_request(request, callback_path, expected_state)? {
            CallbackOutcome::Ignore => {}
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

fn handle_callback_request(
    request: tiny_http::Request,
    callback_path: &str,
    expected_state: &str,
) -> Result<CallbackOutcome, OAuthError> {
    if request.method() != &tiny_http::Method::Get {
        respond_html(request, 405, "Method not allowed.");
        return Ok(CallbackOutcome::Ignore);
    }

    let Ok(parsed) = reqwest::Url::parse(&format!("http://127.0.0.1{}", request.url())) else {
        respond_html(request, 400, "Invalid callback URL.");
        return Ok(CallbackOutcome::Ignore);
    };

    if parsed.path() != callback_path {
        respond_html(request, 404, "Not found.");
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

    let state_valid = state
        .as_deref()
        .is_some_and(|received| constant_time_eq(received.as_bytes(), expected_state.as_bytes()));
    if !state_valid {
        respond_html(request, 400, "Invalid state parameter.");
        // Ignore missing or mismatched state requests so local probes or browser reloads
        // cannot abort an in-flight login attempt.
        return Ok(CallbackOutcome::Ignore);
    }

    if let Some(err_code) = error {
        let detail = match error_description {
            Some(desc) if !desc.trim().is_empty() => format!("{err_code}: {desc}"),
            _ => err_code,
        };
        respond_html(
            request,
            400,
            "Authorization failed. You can close this window.",
        );
        return Err(OAuthError::AuthorizationDenied(detail));
    }

    let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
        respond_html(request, 400, "Missing authorization code.");
        return Err(OAuthError::Callback(
            "callback did not include an authorization code".to_owned(),
        ));
    };

    respond_html(
        request,
        200,
        "Authentication complete. You can close this window.",
    );
    Ok(CallbackOutcome::Code(auth_code))
}

fn respond_html(request: tiny_http::Request, status_code: u16, body_text: &str) {
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>oxide-code</title></head><body><p>{body_text}</p></body></html>"#
    );
    let mut response = tiny_http::Response::from_string(html).with_status_code(status_code);
    for (name, value) in [
        ("Content-Type", "text/html; charset=utf-8"),
        ("Connection", "close"),
    ] {
        if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    _ = request.respond(response);
}

// OpenAI's registered redirect URI uses `localhost`, so map `127.0.0.1` and `localhost`
// to `localhost` in `redirect_uri` while still binding the local socket to `callback_host`.
fn format_redirect_host(host: &str) -> &str {
    let trimmed = host.trim();
    if trimmed == "127.0.0.1" || trimmed.eq_ignore_ascii_case("localhost") {
        "localhost"
    } else {
        trimmed
    }
}

fn format_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;
    use sha2::{Digest as _, Sha256};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        OAuthError, build_authorize_url, constant_time_eq, format_redirect_host,
        generate_pkce_pair, is_invalid_grant_code, parse_oauth_error, run_pkce_login,
        wait_for_callback,
    };
    use crate::config::PluginConfig;
    use crate::test_support::{dummy_emitter, recording_emitter};

    fn bind_test_server() -> (tiny_http::Server, u16) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        let server = tiny_http::Server::from_listener(listener, None).expect("tiny_http server");
        (server, port)
    }

    #[test]
    fn pkce_pair_and_authorize_url_include_required_parameters() {
        let pkce = generate_pkce_pair().expect("generate PKCE pair");
        assert!(pkce.verifier.len() >= 43);
        assert!(pkce.challenge.len() >= 43);
        assert_ne!(pkce.verifier, pkce.challenge);
        let expected_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected_challenge);

        let url = build_authorize_url(
            "https://auth.openai.com",
            "app_test",
            "http://localhost:1455/auth/callback",
            &pkce.challenge,
            "state-xyz",
        )
        .expect("build authorize URL");

        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(query.get("client_id").map(String::as_str), Some("app_test"));
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some("http://localhost:1455/auth/callback")
        );
        assert_eq!(
            query.get("scope").map(String::as_str),
            Some("openid profile email offline_access")
        );
        assert_eq!(
            query.get("code_challenge").map(String::as_str),
            Some(pkce.challenge.as_str())
        );
        assert_eq!(
            query.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(query.get("state").map(String::as_str), Some("state-xyz"));
        assert_eq!(
            query.get("id_token_add_organizations").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            query.get("codex_cli_simplified_flow").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            query.get("originator").map(String::as_str),
            Some("oxide-code")
        );
    }

    #[test]
    fn format_redirect_host_maps_ipv4_loopback_to_localhost() {
        assert_eq!(format_redirect_host("127.0.0.1"), "localhost");
        assert_eq!(format_redirect_host("localhost"), "localhost");
        assert_eq!(format_redirect_host("LOCALHOST"), "localhost");
        assert_eq!(format_redirect_host("::1"), "::1");
    }

    #[test]
    fn constant_time_eq_compares_bytes() {
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn parse_oauth_error_and_invalid_grant_classification() {
        let cases = [
            (
                r#"{"error":"invalid_grant","error_description":"token expired"}"#,
                Some(("invalid_grant", Some("token expired"))),
                true,
            ),
            (
                r#"{"error":{"code":"refresh_token_reused","message":"already rotated"}}"#,
                Some(("refresh_token_reused", Some("already rotated"))),
                true,
            ),
            (
                r#"{"error":{"type":"refresh_token_invalidated"}}"#,
                Some(("refresh_token_invalidated", None)),
                true,
            ),
            (
                r#"{"error_code":"refresh_token_expired"}"#,
                Some(("refresh_token_expired", None)),
                true,
            ),
            (
                r#"{"error":"temporarily_unavailable","error_description":"try later"}"#,
                Some(("temporarily_unavailable", Some("try later"))),
                false,
            ),
            ("not json", None, false),
        ];

        for (body, expected, expected_invalid_grant) in cases {
            let parsed = parse_oauth_error(body);
            assert_eq!(
                parsed
                    .as_ref()
                    .map(|(code, desc)| (code.as_str(), desc.as_deref())),
                expected,
                "body: {body}"
            );
            let is_ig = parsed
                .as_ref()
                .is_some_and(|(code, _)| is_invalid_grant_code(code));
            assert_eq!(is_ig, expected_invalid_grant, "body: {body}");
        }
    }

    #[tokio::test]
    async fn wait_for_callback_ignores_missing_and_mismatched_state_before_valid_code() {
        let (server, port) = bind_test_server();
        let cancel = CancellationToken::new();

        let client = reqwest::Client::new();
        let client_task = tokio::spawn(async move {
            let missing_state = client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?code=no-state"
                ))
                .send()
                .await
                .expect("send missing state");
            assert_eq!(missing_state.status(), reqwest::StatusCode::BAD_REQUEST);

            let wrong_state = client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?code=bad-code&state=wrong-state"
                ))
                .send()
                .await
                .expect("send wrong state");
            assert_eq!(wrong_state.status(), reqwest::StatusCode::BAD_REQUEST);

            let valid = client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?code=good-code&state=expected-state"
                ))
                .send()
                .await
                .expect("send valid callback");
            assert_eq!(valid.status(), reqwest::StatusCode::OK);
        });

        let code = wait_for_callback(
            server,
            "/auth/callback",
            "expected-state",
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .expect("valid callback after invalid state probes must succeed");
        assert_eq!(code, "good-code");

        client_task.await.expect("client task");
    }

    #[tokio::test]
    async fn wait_for_callback_ignores_favicon_non_get_and_forged_error_before_valid_code() {
        let (server, port) = bind_test_server();
        let cancel = CancellationToken::new();

        let client = reqwest::Client::new();
        let client_task = tokio::spawn(async move {
            let favicon = client
                .get(format!("http://127.0.0.1:{port}/favicon.ico"))
                .send()
                .await
                .expect("favicon");
            assert_eq!(favicon.status(), reqwest::StatusCode::NOT_FOUND);

            let post_resp = client
                .post(format!("http://127.0.0.1:{port}/auth/callback"))
                .send()
                .await
                .expect("post");
            assert_eq!(post_resp.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

            let forged = client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?error=access_denied&state=wrong"
                ))
                .send()
                .await
                .expect("forged error");
            assert_eq!(forged.status(), reqwest::StatusCode::BAD_REQUEST);

            let valid = client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?code=real-code&state=expected-state"
                ))
                .send()
                .await
                .expect("valid callback");
            assert_eq!(valid.status(), reqwest::StatusCode::OK);
        });

        let code = wait_for_callback(
            server,
            "/auth/callback",
            "expected-state",
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .expect("valid callback should succeed after ignored probes");
        assert_eq!(code, "real-code");
        client_task.await.expect("client task");
    }

    #[tokio::test]
    async fn wait_for_callback_returns_authorization_denied_with_valid_state() {
        let (server, port) = bind_test_server();
        let cancel = CancellationToken::new();

        let client = reqwest::Client::new();
        let client_task = tokio::spawn(async move {
            client
                .get(format!(
                    "http://127.0.0.1:{port}/auth/callback?error=access_denied&error_description=user+cancelled&state=expected-state"
                ))
                .send()
                .await
                .expect("denied callback")
        });

        let err = wait_for_callback(
            server,
            "/auth/callback",
            "expected-state",
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .expect_err("denied callback must fail");
        assert!(
            matches!(err, OAuthError::AuthorizationDenied(ref msg) if msg.contains("access_denied"))
        );
        let resp = client_task.await.expect("client task");
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn wait_for_callback_handles_timeout_and_cancellation() {
        let (server, _) = bind_test_server();
        let err = wait_for_callback(
            server,
            "/auth/callback",
            "expected-state",
            Duration::from_millis(80),
            &CancellationToken::new(),
        )
        .await
        .expect_err("timeout expected");
        assert!(matches!(err, OAuthError::Timeout { .. }));

        let (server, _) = bind_test_server();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            trigger.cancel();
        });
        let err = wait_for_callback(
            server,
            "/auth/callback",
            "expected-state",
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .expect_err("cancel expected");
        assert!(matches!(err, OAuthError::Cancelled));
    }

    #[tokio::test]
    async fn run_pkce_login_respects_no_browser_and_browser_hook() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "hook-access",
                "expires_in": 3600
            })))
            .mount(&mock_server)
            .await;

        let config = PluginConfig {
            issuer: mock_server.uri(),
            client_id: "app_test".to_owned(),
            callback_host: "127.0.0.1".to_owned(),
            callback_port: 0,
            ..PluginConfig::default()
        };
        let http_client = reqwest::Client::new();

        // With `no_browser = false`, the browser hook receives the authorize URL with
        // `http://localhost:<port>/auth/callback` and `originator=oxide-code`.
        let emitter = dummy_emitter().await;
        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();

        let cb_client = http_client.clone();
        let driver = tokio::spawn(async move {
            let auth_url = url_rx.await.expect("receive auth url");
            let parsed = reqwest::Url::parse(&auth_url).expect("parse auth url");
            let query: std::collections::BTreeMap<_, _> =
                parsed.query_pairs().into_owned().collect();
            assert_eq!(
                query.get("originator").map(String::as_str),
                Some("oxide-code")
            );
            let redirect_uri = query.get("redirect_uri").expect("redirect_uri");
            assert!(
                redirect_uri.starts_with("http://localhost:")
                    && redirect_uri.ends_with("/auth/callback"),
                "unexpected redirect_uri: {redirect_uri}"
            );
            let state = query.get("state").expect("state");
            let cb_url = format!("{redirect_uri}?code=hook-code&state={state}");
            let resp = cb_client.get(cb_url).send().await.expect("send callback");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
        });

        let token = run_pkce_login(
            &config,
            &http_client,
            false,
            Duration::from_secs(5),
            &emitter,
            &CancellationToken::new(),
            move |url| {
                _ = url_tx.send(url.to_owned());
                Ok(())
            },
        )
        .await
        .expect("PKCE login with hook should succeed");
        driver.await.expect("driver");
        assert_eq!(token.access_token, "hook-access");

        // With `no_browser = true`, the browser hook must not run.
        let opened = Arc::new(AtomicBool::new(false));
        let opened_flag = Arc::clone(&opened);
        let err = run_pkce_login(
            &config,
            &http_client,
            true,
            Duration::from_millis(80),
            &emitter,
            &CancellationToken::new(),
            move |_| {
                opened_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect_err("no callback sent, should time out");
        assert!(matches!(err, OAuthError::Timeout { .. }));
        assert!(
            !opened.load(Ordering::SeqCst),
            "no_browser must skip browser launch"
        );

        // When browser launch fails, `run_pkce_login` returns `BrowserLaunchFailed` immediately
        // without emitting a stale PKCE challenge or hanging on the callback listener.
        let (rec_emitter, mut challenges) = recording_emitter().await;
        let err = run_pkce_login(
            &config,
            &http_client,
            false,
            Duration::from_secs(5),
            &rec_emitter,
            &CancellationToken::new(),
            |_| Err("no browser available".to_owned()),
        )
        .await
        .expect_err("browser launch failure must return immediately");
        assert!(matches!(
            err,
            OAuthError::BrowserLaunchFailed(ref msg) if msg.contains("no browser available")
        ));
        drop(rec_emitter);
        assert!(
            challenges.recv().await.is_none(),
            "browser launch failure must not emit a PKCE challenge"
        );
    }
}
