//! Bearer token caching, single-flight 401 retry, and OAuth 2.1 authentication for HTTP MCP.

pub(crate) mod oauth;
pub(crate) mod token_store;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::BoxStream;
use jiff::Timestamp;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use rmcp::model::ClientJsonRpcMessage;
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, SseError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use serde_json::Value;
use sse_stream_rmcp::Sse;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use self::oauth::OAuthTokenProvider;
use crate::mcp::{McpError, auth_required_message, run_auth_command};

const MAX_PROACTIVE_REFRESH_WINDOW: Duration = Duration::from_secs(60);

struct CachedCommandToken {
    token: String,
    expires_at: Option<SystemTime>,
    proactive_window: Duration,
}

impl std::fmt::Debug for CachedCommandToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedCommandToken")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("proactive_window", &self.proactive_window)
            .finish()
    }
}

#[derive(Default)]
struct AuthCommandState {
    cached: Option<CachedCommandToken>,
    generation: u64,
}

/// In-memory bearer token cache for `auth_command` with TTL expiration, proactive refresh, and
/// single-flight 401 recovery.
pub(crate) struct AuthCommandCache {
    command: Vec<String>,
    configured_ttl: Option<Duration>,
    timeout: Duration,
    state: Mutex<AuthCommandState>,
}

impl AuthCommandCache {
    /// Creates a new cache backed by `command`, optional fallback `configured_ttl`, and execution
    /// `timeout`.
    pub(crate) fn new(
        command: Vec<String>,
        configured_ttl: Option<Duration>,
        timeout: Duration,
    ) -> Self {
        Self {
            command,
            configured_ttl,
            timeout,
            state: Mutex::new(AuthCommandState::default()),
        }
    }

    /// Returns a cached bearer token and its generation counter, invoking `auth_command` when no
    /// cached token exists or the cached token is within its proactive refresh window.
    pub(crate) async fn get_token(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(String, u64), McpError> {
        let mut guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            guard = self.state.lock() => guard,
        };
        if let Some(entry) = &guard.cached
            && !is_command_token_stale(entry, SystemTime::now())
        {
            return Ok((entry.token.clone(), guard.generation));
        }

        self.refresh_locked(&mut guard, cancel).await
    }

    /// Forces a single-flight refresh after HTTP 401 for `failed_generation`.
    ///
    /// If another caller already refreshed the token (advancing `generation`), returns the newly
    /// cached token without re-executing `auth_command`.
    pub(crate) async fn refresh_after_401(
        &self,
        failed_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<String, McpError> {
        let mut guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            guard = self.state.lock() => guard,
        };
        if guard.generation > failed_generation
            && let Some(entry) = &guard.cached
        {
            return Ok(entry.token.clone());
        }

        let (token, _gen) = self.refresh_locked(&mut guard, cancel).await?;
        Ok(token)
    }

    async fn refresh_locked(
        &self,
        guard: &mut AuthCommandState,
        cancel: &CancellationToken,
    ) -> Result<(String, u64), McpError> {
        let raw = run_auth_command(&self.command, self.timeout, cancel).await?;
        let now = SystemTime::now();
        let entry = parse_auth_command_output(&raw, self.configured_ttl, now)?;
        let token = entry.token.clone();
        guard.cached = Some(entry);
        guard.generation = guard.generation.saturating_add(1);
        Ok((token, guard.generation))
    }
}

fn is_command_token_stale(entry: &CachedCommandToken, now: SystemTime) -> bool {
    let Some(expires_at) = entry.expires_at else {
        return false;
    };
    let refresh_at = expires_at
        .checked_sub(entry.proactive_window)
        .unwrap_or(UNIX_EPOCH);
    now >= refresh_at
}

fn proactive_window_for_ttl(ttl: Duration) -> Duration {
    (ttl / 2).min(MAX_PROACTIVE_REFRESH_WINDOW)
}

/// Parses plain-text or JSON (`token` / `access_token` + optional `expires_at` / `expires_in`)
/// output from `auth_command`.
fn parse_auth_command_output(
    raw: &str,
    configured_ttl: Option<Duration>,
    now: SystemTime,
) -> Result<CachedCommandToken, McpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpError::AuthCommand {
            reason: "auth_command produced empty output".to_owned(),
        });
    }

    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed).map_err(|_| McpError::AuthCommand {
            reason: "auth_command produced invalid JSON".to_owned(),
        })?;
        let obj = value.as_object().ok_or_else(|| McpError::AuthCommand {
            reason: "auth_command JSON output must be an object".to_owned(),
        })?;
        let token = obj
            .get("token")
            .or_else(|| obj.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::AuthCommand {
                reason:
                    "auth_command JSON output must include a non-empty `token` or `access_token`"
                        .to_owned(),
            })?
            .to_owned();

        let (expires_at, ttl) = parse_json_expiry(obj, configured_ttl, now)?;
        let proactive_window = ttl.map_or(Duration::ZERO, proactive_window_for_ttl);
        return Ok(CachedCommandToken {
            token,
            expires_at,
            proactive_window,
        });
    }

    let (expires_at, proactive_window) = match configured_ttl {
        Some(ttl) => (now.checked_add(ttl), proactive_window_for_ttl(ttl)),
        None => (None, Duration::ZERO),
    };
    Ok(CachedCommandToken {
        token: trimmed.to_owned(),
        expires_at,
        proactive_window,
    })
}

fn parse_json_expiry(
    obj: &serde_json::Map<String, Value>,
    configured_ttl: Option<Duration>,
    now: SystemTime,
) -> Result<(Option<SystemTime>, Option<Duration>), McpError> {
    if let Some(val) = obj.get("expires_at") {
        let expires_at = parse_expires_at_value(val)?;
        let remaining = expires_at.duration_since(now).unwrap_or(Duration::ZERO);
        return Ok((Some(expires_at), Some(remaining)));
    }

    if let Some(val) = obj.get("expires_in") {
        let secs = val.as_u64().ok_or_else(|| McpError::AuthCommand {
            reason: "auth_command JSON `expires_in` must be a non-negative integer".to_owned(),
        })?;
        let ttl = Duration::from_secs(secs);
        return Ok((now.checked_add(ttl), Some(ttl)));
    }

    match configured_ttl {
        Some(ttl) => Ok((now.checked_add(ttl), Some(ttl))),
        None => Ok((None, None)),
    }
}

fn parse_expires_at_value(val: &Value) -> Result<SystemTime, McpError> {
    if let Some(secs) = val.as_u64() {
        return checked_unix_timestamp(secs);
    }
    if let Some(secs) = val.as_i64() {
        if secs < 0 {
            return Ok(UNIX_EPOCH);
        }
        return checked_unix_timestamp(secs.cast_unsigned());
    }
    if let Some(text) = val.as_str() {
        let ts: Timestamp = text.trim().parse().map_err(|_| McpError::AuthCommand {
            reason: "auth_command JSON `expires_at` must be a Unix timestamp or RFC 3339 string"
                .to_owned(),
        })?;
        let secs = ts.as_second();
        if secs < 0 {
            return Ok(UNIX_EPOCH);
        }
        return checked_unix_timestamp(secs.cast_unsigned());
    }
    Err(McpError::AuthCommand {
        reason: "auth_command JSON `expires_at` must be a Unix timestamp or RFC 3339 string"
            .to_owned(),
    })
}

fn checked_unix_timestamp(secs: u64) -> Result<SystemTime, McpError> {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(secs))
        .ok_or_else(|| McpError::AuthCommand {
            reason: "auth_command JSON `expires_at` timestamp out of range".to_owned(),
        })
}

/// Dynamic bearer authentication provider attached to [`AuthenticatingHttpClient`].
#[derive(Clone)]
pub(crate) enum BearerAuthProvider {
    /// Cached `auth_command` execution with TTL and single-flight 401 refresh.
    AuthCommand(Arc<AuthCommandCache>),
    /// OAuth 2.1 bearer token store with file-locked silent refresh.
    OAuth(Arc<OAuthTokenProvider>),
}

impl BearerAuthProvider {
    async fn get_token(&self, cancel: &CancellationToken) -> Result<(String, u64), McpError> {
        match self {
            Self::AuthCommand(cache) => cache.get_token(cancel).await,
            Self::OAuth(oauth) => oauth.get_token(cancel).await,
        }
    }

    async fn refresh_after_401(
        &self,
        failed_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<String, McpError> {
        match self {
            Self::AuthCommand(cache) => cache.refresh_after_401(failed_generation, cancel).await,
            Self::OAuth(oauth) => oauth.refresh_after_401(failed_generation, cancel).await,
        }
    }

    const fn is_oauth(&self) -> bool {
        matches!(self, Self::OAuth(_))
    }
}

/// `rmcp` Streamable HTTP client wrapper attaching dynamic bearer tokens and performing at most
/// one single-flight refresh retry on HTTP 401.
#[derive(Clone)]
pub(crate) struct AuthenticatingHttpClient {
    inner: reqwest::Client,
    auth: Option<BearerAuthProvider>,
    cancel: CancellationToken,
    server_name: String,
}

impl AuthenticatingHttpClient {
    /// Creates a new authenticating Streamable HTTP client wrapping `inner`.
    pub(crate) fn new(
        inner: reqwest::Client,
        auth: Option<BearerAuthProvider>,
        cancel: CancellationToken,
        server_name: String,
    ) -> Self {
        Self {
            inner,
            auth,
            cancel,
            server_name,
        }
    }

    fn should_attach_dynamic_auth(
        &self,
        auth_header: Option<&str>,
        custom_headers: &HashMap<HeaderName, HeaderValue>,
    ) -> Option<&BearerAuthProvider> {
        if auth_header.is_some() || custom_headers.contains_key(&AUTHORIZATION) {
            return None;
        }
        self.auth.as_ref()
    }

    fn map_provider_error(err: McpError) -> StreamableHttpError<reqwest::Error> {
        match err {
            McpError::AuthRequired { message, .. } => {
                StreamableHttpError::AuthRequired(AuthRequiredError::new(message))
            }
            other => StreamableHttpError::UnexpectedServerResponse(Cow::Owned(other.to_string())),
        }
    }

    fn map_post_retry_error(
        &self,
        provider: &BearerAuthProvider,
        err: StreamableHttpError<reqwest::Error>,
    ) -> StreamableHttpError<reqwest::Error> {
        if provider.is_oauth() && is_http_401(&err) {
            StreamableHttpError::AuthRequired(AuthRequiredError::new(auth_required_message(
                &self.server_name,
            )))
        } else {
            err
        }
    }

    async fn execute_with_auth<T, F, Fut>(
        &self,
        auth_header: Option<String>,
        custom_headers: &HashMap<HeaderName, HeaderValue>,
        mut call: F,
    ) -> Result<T, StreamableHttpError<reqwest::Error>>
    where
        F: FnMut(Option<String>) -> Fut,
        Fut: std::future::Future<Output = Result<T, StreamableHttpError<reqwest::Error>>>,
    {
        let Some(provider) =
            self.should_attach_dynamic_auth(auth_header.as_deref(), custom_headers)
        else {
            return call(auth_header).await;
        };

        let (token, generation) = provider
            .get_token(&self.cancel)
            .await
            .map_err(Self::map_provider_error)?;

        match call(Some(token)).await {
            Ok(resp) => Ok(resp),
            Err(err) if is_http_401(&err) => {
                let refreshed = provider
                    .refresh_after_401(generation, &self.cancel)
                    .await
                    .map_err(Self::map_provider_error)?;
                call(Some(refreshed))
                    .await
                    .map_err(|retry_err| self.map_post_retry_error(provider, retry_err))
            }
            Err(err) => Err(err),
        }
    }
}

fn is_http_401(err: &StreamableHttpError<reqwest::Error>) -> bool {
    match err {
        StreamableHttpError::AuthRequired(_) => true,
        StreamableHttpError::HttpStatus(status) => status.status == 401,
        StreamableHttpError::Client(reqwest_err) => {
            reqwest_err.status() == Some(StatusCode::UNAUTHORIZED)
        }
        StreamableHttpError::UnexpectedServerResponse(msg) => msg.starts_with("HTTP 401"),
        _ => false,
    }
}

impl StreamableHttpClient for AuthenticatingHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_sse_event_size;
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.execute_with_auth(auth_header, &custom_headers, |token| {
            self.inner.post_message_with_response_limits(
                Arc::clone(&uri),
                message.clone(),
                session_id.clone(),
                token,
                custom_headers.clone(),
                limits,
            )
        })
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.execute_with_auth(auth_header, &custom_headers, |token| {
            self.inner.delete_session(
                Arc::clone(&uri),
                Arc::clone(&session_id),
                token,
                custom_headers.clone(),
            )
        })
        .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        let limits = StreamableHttpResponseLimits::default();
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            limits.max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.execute_with_auth(auth_header, &custom_headers, |token| {
            self.inner.get_stream_with_max_sse_event_size(
                Arc::clone(&uri),
                session_id.clone(),
                last_event_id.clone(),
                token,
                custom_headers.clone(),
                max_sse_event_size,
            )
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use rmcp::model::{ClientJsonRpcMessage, ClientNotification, InitializedNotification};
    use rmcp::transport::streamable_http_client::{
        AuthRequiredError, HttpStatusError, StreamableHttpClient as _, StreamableHttpError,
    };
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::oauth::OAuthTokenProvider;
    use super::token_store::{StoredToken, open_token_store, token_store_key};
    use super::{
        AuthCommandCache, AuthenticatingHttpClient, BearerAuthProvider, is_command_token_stale,
        is_http_401, parse_auth_command_output,
    };
    use crate::config::OAuthConfig;

    #[test]
    fn parse_auth_command_output_supports_plain_text_and_json_formats() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);

        let plain =
            parse_auth_command_output("  plain-token-1 \n", Some(Duration::from_secs(120)), now)
                .expect("plain token");
        assert_eq!(plain.token, "plain-token-1");
        assert_eq!(plain.expires_at, Some(now + Duration::from_secs(120)));
        assert_eq!(plain.proactive_window, Duration::from_secs(60));
        assert!(!is_command_token_stale(
            &plain,
            now + Duration::from_secs(59)
        ));
        assert!(is_command_token_stale(
            &plain,
            now + Duration::from_secs(60)
        ));
        let debug = format!("{plain:?}");
        assert!(!debug.contains("plain-token-1"));
        assert!(debug.contains("[REDACTED]"));

        let no_ttl = parse_auth_command_output("no-ttl-tok", None, now).expect("plain no ttl");
        assert_eq!(no_ttl.expires_at, None);
        assert!(!is_command_token_stale(
            &no_ttl,
            now + Duration::from_secs(9_999)
        ));

        let short_ttl = parse_auth_command_output("tok", Some(Duration::from_secs(20)), now)
            .expect("short ttl");
        assert_eq!(short_ttl.proactive_window, Duration::from_secs(10));

        let json_in = parse_auth_command_output(
            r#"{"access_token":"json-tok-1","expires_in":300}"#,
            None,
            now,
        )
        .expect("json expires_in");
        assert_eq!(json_in.token, "json-tok-1");
        assert_eq!(json_in.expires_at, Some(now + Duration::from_secs(300)));
        assert_eq!(json_in.proactive_window, Duration::from_secs(60));

        let json_fallback_ttl = parse_auth_command_output(
            r#"{"token":"json-fallback"}"#,
            Some(Duration::from_secs(60)),
            now,
        )
        .expect("json fallback ttl");
        assert_eq!(
            json_fallback_ttl.expires_at,
            Some(now + Duration::from_secs(60))
        );
        let json_no_ttl =
            parse_auth_command_output(r#"{"token":"json-no-ttl"}"#, None, now).expect("json");
        assert_eq!(json_no_ttl.expires_at, None);

        let json_at_epoch =
            parse_auth_command_output(r#"{"token":"json-tok-2","expires_at":1500}"#, None, now)
                .expect("json epoch expires_at");
        assert_eq!(json_at_epoch.token, "json-tok-2");
        assert_eq!(
            json_at_epoch.expires_at,
            Some(UNIX_EPOCH + Duration::from_mins(25))
        );

        let json_at_rfc3339 = parse_auth_command_output(
            r#"{"token":"json-tok-3","expires_at":"2099-01-01T00:00:00Z"}"#,
            None,
            now,
        )
        .expect("json rfc3339 expires_at");
        assert_eq!(json_at_rfc3339.token, "json-tok-3");
        assert_eq!(
            json_at_rfc3339.expires_at,
            Some(UNIX_EPOCH + Duration::from_hours(1_130_808))
        );

        let neg_epoch = parse_auth_command_output(r#"{"token":"tok","expires_at":-5}"#, None, now)
            .expect("neg");
        assert_eq!(neg_epoch.expires_at, Some(UNIX_EPOCH));

        let pre_epoch_rfc = parse_auth_command_output(
            r#"{"token":"tok","expires_at":"1969-12-31T23:59:59Z"}"#,
            None,
            now,
        )
        .expect("pre-epoch rfc3339");
        assert_eq!(pre_epoch_rfc.expires_at, Some(UNIX_EPOCH));
    }

    #[test]
    fn parse_auth_command_output_rejects_invalid_inputs_without_leaking_stdout() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);

        for invalid in [
            "   \n",
            "{not-valid-json",
            r#"{"secret":"should-not-leak"}"#,
            r#"{"token":"tok","expires_in":"not-a-number"}"#,
            r#"{"token":"tok","expires_at":"not-a-timestamp"}"#,
            r#"{"token":"tok","expires_at":true}"#,
            r#"{"token":"tok","expires_at":18446744073709551615}"#,
        ] {
            let err = parse_auth_command_output(invalid, None, now)
                .expect_err("invalid auth_command output must fail");
            assert!(
                !err.to_string().contains("should-not-leak"),
                "error message must never leak command stdout: {err}"
            );
        }

        assert!(is_http_401(&StreamableHttpError::AuthRequired(
            AuthRequiredError::new("auth required".to_owned()),
        )));
        assert!(is_http_401(&StreamableHttpError::HttpStatus(
            HttpStatusError::new(401, None),
        )));
        assert!(!is_http_401(&StreamableHttpError::HttpStatus(
            HttpStatusError::new(500, None),
        )));
        assert!(is_http_401(&StreamableHttpError::UnexpectedServerResponse(
            Cow::Borrowed("HTTP 401 Unauthorized"),
        )));
        assert!(!is_http_401(
            &StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed("HTTP 500")),
        ));
    }

    #[tokio::test]
    async fn auth_command_cache_caches_tokens_and_single_flights_401_refresh() {
        let dir = TempDir::new().expect("tempdir");
        let counter_path = dir.path().join("count.txt");
        let script_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_counter.sh");

        let cache = Arc::new(AuthCommandCache::new(
            vec![
                script_path.to_string_lossy().into_owned(),
                counter_path.to_string_lossy().into_owned(),
            ],
            Some(Duration::from_secs(300)),
            Duration::from_secs(5),
        ));
        let cancel = CancellationToken::new();

        let (t1, g1) = cache.get_token(&cancel).await.expect("first fetch");
        let (t2, g2) = cache.get_token(&cancel).await.expect("cached fetch");
        assert_eq!(t1, "tok-1");
        assert_eq!(t2, "tok-1");
        assert_eq!(g1, 1);
        assert_eq!(g2, 1);

        // Two concurrent 401 refresh calls for generation 1 must execute auth_command only once.
        let (r1, r2) = tokio::join!(
            cache.refresh_after_401(g1, &cancel),
            cache.refresh_after_401(g1, &cancel)
        );
        assert_eq!(r1.expect("r1"), "tok-2");
        assert_eq!(r2.expect("r2"), "tok-2");
        assert_eq!(
            fs::read_to_string(&counter_path)
                .expect("read count")
                .trim(),
            "2"
        );
    }

    #[tokio::test]
    async fn authenticating_http_client_retries_401_across_methods_and_skips_non_401() {
        let server = MockServer::start().await;
        let uri: Arc<str> = Arc::from(format!("{}/mcp", server.uri()));
        let dir = TempDir::new().expect("tempdir");
        let counter_path = dir.path().join("count.txt");
        let script_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_counter.sh");

        let cache = Arc::new(AuthCommandCache::new(
            vec![
                script_path.to_string_lossy().into_owned(),
                counter_path.to_string_lossy().into_owned(),
            ],
            Some(Duration::from_secs(300)),
            Duration::from_secs(5),
        ));
        let client = AuthenticatingHttpClient::new(
            reqwest::Client::new(),
            Some(BearerAuthProvider::AuthCommand(cache)),
            CancellationToken::new(),
            "remote".to_owned(),
        );

        mount_401_then_ok(
            &server,
            "POST",
            "tok-1",
            "tok-2",
            ResponseTemplate::new(202),
            2,
        )
        .await;
        let msg = ClientJsonRpcMessage::notification(ClientNotification::InitializedNotification(
            InitializedNotification::default(),
        ));
        _ = client
            .post_message(Arc::clone(&uri), msg.clone(), None, None, HashMap::new())
            .await
            .expect("post_message retries 401");
        _ = client
            .post_message_with_max_sse_event_size(
                Arc::clone(&uri),
                msg,
                None,
                None,
                HashMap::new(),
                4096,
            )
            .await
            .expect("post_message_with_max_sse_event_size reuses cached tok-2");

        mount_401_then_ok(
            &server,
            "DELETE",
            "tok-2",
            "tok-3",
            ResponseTemplate::new(200),
            1,
        )
        .await;
        client
            .delete_session(
                Arc::clone(&uri),
                Arc::from("session-1"),
                None,
                HashMap::new(),
            )
            .await
            .expect("delete_session retries 401");

        mount_401_then_ok(
            &server,
            "GET",
            "tok-3",
            "tok-4",
            ResponseTemplate::new(200).insert_header("content-type", "text/event-stream"),
            1,
        )
        .await;
        _ = client
            .get_stream(
                Arc::clone(&uri),
                Some(Arc::from("session-1")),
                None,
                None,
                HashMap::new(),
            )
            .await
            .expect("get_stream retries 401");

        // Non-401 error (500) is NOT retried and propagates directly.
        Mock::given(method("DELETE"))
            .and(path("/mcp-err"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let err = client
            .delete_session(
                Arc::from(format!("{}/mcp-err", server.uri())),
                Arc::from("session-1"),
                None,
                HashMap::new(),
            )
            .await
            .expect_err("500 must fail without retrying");
        assert!(!is_http_401(&err));
    }

    #[tokio::test]
    async fn authenticating_http_client_maps_oauth_errors_to_auth_required() {
        let server = MockServer::start().await;
        let uri: Arc<str> = Arc::from(format!("{}/mcp", server.uri()));
        let dir = TempDir::new().expect("tempdir");
        let store = open_token_store(dir.path().join("oauth-tokens.json"));
        let oauth_provider = Arc::new(OAuthTokenProvider::new(
            "oauth-srv".to_owned(),
            uri.to_string(),
            OAuthConfig::default(),
            reqwest::Client::new(),
            store.clone(),
        ));
        let oauth_client = AuthenticatingHttpClient::new(
            reqwest::Client::new(),
            Some(BearerAuthProvider::OAuth(oauth_provider)),
            CancellationToken::new(),
            "oauth-srv".to_owned(),
        );
        let err = oauth_client
            .delete_session(
                Arc::clone(&uri),
                Arc::from("session-1"),
                None,
                HashMap::new(),
            )
            .await
            .expect_err("empty oauth store must return AuthRequired");
        assert!(matches!(err, StreamableHttpError::AuthRequired(_)));

        // OAuth provider: persistent 401 after refresh maps to StreamableHttpError::AuthRequired.
        let base_uri = server.uri();
        let key = token_store_key(&uri, None);
        store
            .save(
                &key,
                StoredToken {
                    access_token: "stale-oauth-tok".to_owned(),
                    refresh_token: Some("refresh-tok-1".to_owned()),
                    expires_at: None,
                    ttl_secs: None,
                    client_id: Some("oauth-client".to_owned()),
                    client_secret: None,
                    token_endpoint: Some(format!("{base_uri}/token")),
                    scopes: None,
                },
                &CancellationToken::new(),
            )
            .await
            .expect("save oauth token");
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "refreshed-oauth-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/mcp-oauth-401"))
            .respond_with(ResponseTemplate::new(401))
            .expect(2)
            .mount(&server)
            .await;
        let err = oauth_client
            .delete_session(
                Arc::from(format!("{base_uri}/mcp-oauth-401")),
                Arc::from("session-1"),
                None,
                HashMap::new(),
            )
            .await
            .expect_err("persistent oauth 401 must return AuthRequired");
        assert!(matches!(err, StreamableHttpError::AuthRequired(_)));
    }

    async fn mount_401_then_ok(
        server: &MockServer,
        http_method: &str,
        stale_token: &str,
        fresh_token: &str,
        ok_response: ResponseTemplate,
        ok_hits: u64,
    ) {
        Mock::given(method(http_method))
            .and(path("/mcp"))
            .and(header("authorization", format!("Bearer {stale_token}")))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method(http_method))
            .and(path("/mcp"))
            .and(header("authorization", format!("Bearer {fresh_token}")))
            .respond_with(ok_response)
            .expect(ok_hits)
            .mount(server)
            .await;
    }
}
