//! OAuth 2.0 + PKCE (`S256`) loopback authorization, token exchange, and token refresh.

use std::future::Future;
use std::time::Duration;

use ox_jsonrpc::NotificationSender;
use ox_oauth::callback::{CallbackError, LoopbackCallbackListener, format_host_port};
use ox_oauth::pkce::{RandomError, generate_pkce_pair, generate_random_token};
use ox_oauth::token::{encode_form_urlencoded, unix_now_secs};
use ox_protocol::plugin::{
    AuthChallengeParams, HOST_METHOD_NOTICE, HostNoticeParams, METHOD_AUTH_CHALLENGE,
    PluginNoticeSeverity,
};
use serde::Deserialize;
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
    #[error(transparent)]
    Random(#[from] RandomError),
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

impl From<CallbackError> for OAuthError {
    fn from(err: CallbackError) -> Self {
        match err {
            CallbackError::AddrInUse { addr } => Self::CallbackBindAddrInUse { addr },
            CallbackError::Server(msg) => Self::Callback(msg),
            CallbackError::AuthorizationDenied(msg) => Self::AuthorizationDenied(msg),
            CallbackError::Timeout { timeout_secs } => Self::Timeout { timeout_secs },
            CallbackError::Cancelled => Self::Cancelled,
        }
    }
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
pub(crate) async fn run_pkce_login<F, Fut>(
    config: &PluginConfig,
    http_client: &reqwest::Client,
    no_browser: bool,
    callback_timeout: Duration,
    emitter: &ChallengeEmitter,
    cancel: &CancellationToken,
    open_browser: F,
) -> Result<TokenResponse, OAuthError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let listener = LoopbackCallbackListener::bind(
        &config.callback_host,
        config.callback_port,
        config.callback_path.clone(),
    )?;

    let redirect_host = format_redirect_host(&config.callback_host);
    let redirect_host_port = format_host_port(redirect_host, listener.port());
    let callback_path = listener.callback_path();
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
            res = open_browser(launch_url) => res,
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

    let code = listener
        .wait_for_code(&state, callback_timeout, cancel)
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
    let body = encode_form_urlencoded(form);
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

/// Opens `url` in the system default web browser with stdout and stderr suppressed.
pub(crate) async fn open_browser_url(url: String) -> Result<(), String> {
    ox_sys::process::open_in_browser(&url)
        .await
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use ox_oauth::pkce::{generate_pkce_pair, s256_challenge};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        OAuthError, build_authorize_url, format_redirect_host, is_invalid_grant_code,
        parse_oauth_error, run_pkce_login,
    };
    use crate::config::PluginConfig;
    use crate::test_support::{dummy_emitter, recording_emitter};

    #[test]
    fn pkce_pair_and_authorize_url_include_required_parameters() {
        let pkce = generate_pkce_pair().expect("generate PKCE pair");
        assert!(pkce.verifier.len() >= 43);
        assert!(pkce.challenge.len() >= 43);
        assert_ne!(pkce.verifier, pkce.challenge);
        assert_eq!(pkce.challenge, s256_challenge(&pkce.verifier));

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
            move |url| async move {
                _ = url_tx.send(url);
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
            move |_| async move {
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
            |_| async { Err("no browser available".to_owned()) },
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
