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
        let mut guard = self.state.lock().await;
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
        let mut guard = self.state.lock().await;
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
        return Ok(UNIX_EPOCH + Duration::from_secs(secs));
    }
    if let Some(secs) = val.as_i64() {
        if secs < 0 {
            return Ok(UNIX_EPOCH);
        }
        return Ok(UNIX_EPOCH + Duration::from_secs(secs.cast_unsigned()));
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
        return Ok(UNIX_EPOCH + Duration::from_secs(secs.cast_unsigned()));
    }
    Err(McpError::AuthCommand {
        reason: "auth_command JSON `expires_at` must be a Unix timestamp or RFC 3339 string"
            .to_owned(),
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
        let Some(provider) =
            self.should_attach_dynamic_auth(auth_header.as_deref(), &custom_headers)
        else {
            return self
                .inner
                .post_message_with_response_limits(
                    uri,
                    message,
                    session_id,
                    auth_header,
                    custom_headers,
                    limits,
                )
                .await;
        };

        let (token, generation) = provider
            .get_token(&self.cancel)
            .await
            .map_err(Self::map_provider_error)?;

        let first = self
            .inner
            .post_message_with_response_limits(
                Arc::clone(&uri),
                message.clone(),
                session_id.clone(),
                Some(token),
                custom_headers.clone(),
                limits,
            )
            .await;

        match first {
            Ok(resp) => Ok(resp),
            Err(err) if is_http_401(&err) => {
                let refreshed = provider
                    .refresh_after_401(generation, &self.cancel)
                    .await
                    .map_err(Self::map_provider_error)?;
                self.inner
                    .post_message_with_response_limits(
                        uri,
                        message,
                        session_id,
                        Some(refreshed),
                        custom_headers,
                        limits,
                    )
                    .await
                    .map_err(|retry_err| self.map_post_retry_error(provider, retry_err))
            }
            Err(err) => Err(err),
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let Some(provider) =
            self.should_attach_dynamic_auth(auth_header.as_deref(), &custom_headers)
        else {
            return self
                .inner
                .delete_session(uri, session_id, auth_header, custom_headers)
                .await;
        };

        let (token, generation) = provider
            .get_token(&self.cancel)
            .await
            .map_err(Self::map_provider_error)?;

        let first = self
            .inner
            .delete_session(
                Arc::clone(&uri),
                Arc::clone(&session_id),
                Some(token),
                custom_headers.clone(),
            )
            .await;

        match first {
            Ok(()) => Ok(()),
            Err(err) if is_http_401(&err) => {
                let refreshed = provider
                    .refresh_after_401(generation, &self.cancel)
                    .await
                    .map_err(Self::map_provider_error)?;
                self.inner
                    .delete_session(uri, session_id, Some(refreshed), custom_headers)
                    .await
                    .map_err(|retry_err| self.map_post_retry_error(provider, retry_err))
            }
            Err(err) => Err(err),
        }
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
        let Some(provider) =
            self.should_attach_dynamic_auth(auth_header.as_deref(), &custom_headers)
        else {
            return self
                .inner
                .get_stream_with_max_sse_event_size(
                    uri,
                    session_id,
                    last_event_id,
                    auth_header,
                    custom_headers,
                    max_sse_event_size,
                )
                .await;
        };

        let (token, generation) = provider
            .get_token(&self.cancel)
            .await
            .map_err(Self::map_provider_error)?;

        let first = self
            .inner
            .get_stream_with_max_sse_event_size(
                Arc::clone(&uri),
                session_id.clone(),
                last_event_id.clone(),
                Some(token),
                custom_headers.clone(),
                max_sse_event_size,
            )
            .await;

        match first {
            Ok(stream) => Ok(stream),
            Err(err) if is_http_401(&err) => {
                let refreshed = provider
                    .refresh_after_401(generation, &self.cancel)
                    .await
                    .map_err(Self::map_provider_error)?;
                self.inner
                    .get_stream_with_max_sse_event_size(
                        uri,
                        session_id,
                        last_event_id,
                        Some(refreshed),
                        custom_headers,
                        max_sse_event_size,
                    )
                    .await
                    .map_err(|retry_err| self.map_post_retry_error(provider, retry_err))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{AuthCommandCache, is_command_token_stale, parse_auth_command_output};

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
        assert!(json_at_rfc3339.expires_at.is_some());

        let err = parse_auth_command_output(r#"{"secret":"should-not-leak"}"#, None, now)
            .expect_err("missing token field must fail");
        assert!(
            !err.to_string().contains("should-not-leak"),
            "error message must never leak command stdout: {err}"
        );
    }

    #[tokio::test]
    async fn auth_command_cache_caches_tokens_and_single_flights_401_refresh() {
        let dir = TempDir::new().expect("tempdir");
        let counter_path = dir.path().join("count.txt");
        let script_path = dir.path().join("auth.sh");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nc=0\nif [ -f '{0}' ]; then c=$(cat '{0}'); fi\nc=$((c + 1))\necho \"$c\" > '{0}'\necho \"tok-$c\"\n",
                counter_path.display()
            ),
        )
        .expect("write script");
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).expect("chmod");

        let cache = Arc::new(AuthCommandCache::new(
            vec![script_path.to_string_lossy().into_owned()],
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
}
