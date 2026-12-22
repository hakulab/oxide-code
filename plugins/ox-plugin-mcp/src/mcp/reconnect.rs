//! Bounded exponential-backoff reconnection, error classification, and HTTP diagnostics.

use std::error::Error as StdError;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use rmcp::service::{ClientInitializeError, ServiceError};
use rmcp::transport::common::client_side_sse::{ExponentialBackoff, SseRetryPolicy};
use rmcp::transport::streamable_http_client::{HttpStatusError, StreamableHttpError};
use rmcp::transport::worker::WorkerQuitReason;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::McpError;

/// Default maximum connection attempts for bounded HTTP reconnection.
pub(super) const DEFAULT_RECONNECT_MAX_ATTEMPTS: usize = 3;
/// Default initial backoff delay before the first retry.
pub(super) const DEFAULT_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
/// Default maximum backoff delay between retries.
pub(super) const DEFAULT_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(5);

const TLS_ERROR_MARKERS: [&str; 15] = [
    "certificate",
    "tls",
    "ssl",
    "rustls",
    "webpki",
    "unknown issuer",
    "invalid peer",
    "self-signed",
    "self signed",
    "unknown ca",
    "handshake",
    "corrupt message",
    "invalidcontenttype",
    "fatal alert",
    "untrusted",
];

const PROXY_ERROR_MARKERS: [&str; 3] = ["proxy", "tunnel", "socks"];

/// Bounded exponential-backoff policy for remote MCP HTTP reconnection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconnectPolicy {
    pub(super) max_attempts: usize,
    pub(super) initial_backoff: Duration,
    pub(super) max_backoff: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_RECONNECT_MAX_ATTEMPTS,
            initial_backoff: DEFAULT_RECONNECT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_RECONNECT_MAX_BACKOFF,
        }
    }
}

impl ReconnectPolicy {
    /// Computes the delay before the retry at 0-based `retry_index`, honoring a numeric
    /// `Retry-After` hint while clamping to `max_backoff`.
    pub(super) fn delay_for_retry(
        &self,
        retry_index: usize,
        retry_after_secs: Option<u64>,
    ) -> Duration {
        let exponent = u32::try_from(retry_index).unwrap_or(u32::MAX);
        let multiplier = 2u32.saturating_pow(exponent);
        let computed = self
            .initial_backoff
            .saturating_mul(multiplier)
            .min(self.max_backoff);

        match retry_after_secs {
            Some(secs) => computed.max(Duration::from_secs(secs).min(self.max_backoff)),
            None => computed,
        }
    }

    /// Builds a bounded `rmcp` SSE retry policy matching this reconnect policy.
    pub(super) fn sse_retry_policy(&self) -> Arc<dyn SseRetryPolicy> {
        let mut backoff = ExponentialBackoff::default();
        backoff.max_times = Some(self.max_attempts);
        backoff.base_duration = self.initial_backoff;
        backoff.max_delay = Some(self.max_backoff);
        Arc::new(backoff)
    }
}

/// Classification outcome deciding whether an error should be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryDecision {
    /// Error is transient and eligible for another attempt after backoff.
    Retry {
        /// Optional server-provided `Retry-After` delay in seconds.
        retry_after_secs: Option<u64>,
    },
    /// Error is permanent or non-retryable and should fail immediately.
    FailFast,
}

/// Failure returned when [`retry_with_backoff`] stops without a successful attempt.
#[derive(Debug)]
pub(super) enum RetryFailure<E> {
    /// The caller's cancellation token fired before or during an attempt or backoff sleep.
    Cancelled,
    /// Retries stopped because the error was non-retryable, attempts ran out, or the deadline
    /// could not accommodate another backoff sleep.
    Exhausted(E),
}

/// Executes `attempt` with bounded exponential backoff, cancellation, and an optional deadline.
pub(super) async fn retry_with_backoff<T, E, Fut, F, Classify>(
    policy: ReconnectPolicy,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
    mut attempt: F,
    mut classify: Classify,
) -> Result<T, RetryFailure<E>>
where
    Fut: Future<Output = Result<T, E>>,
    F: FnMut(usize) -> Fut,
    Classify: FnMut(&E) -> RetryDecision,
{
    let max_attempts = policy.max_attempts.max(1);

    for attempt_idx in 0..max_attempts {
        if cancel.is_cancelled() {
            return Err(RetryFailure::Cancelled);
        }

        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(RetryFailure::Cancelled),
            res = attempt(attempt_idx) => res,
        };

        match result {
            Ok(value) => return Ok(value),

            Err(error) => match classify(&error) {
                RetryDecision::FailFast => return Err(RetryFailure::Exhausted(error)),

                RetryDecision::Retry { retry_after_secs } => {
                    if attempt_idx + 1 >= max_attempts {
                        return Err(RetryFailure::Exhausted(error));
                    }

                    let delay = policy.delay_for_retry(attempt_idx, retry_after_secs);
                    if let Some(limit) = deadline {
                        let remaining = limit.saturating_duration_since(Instant::now());
                        if remaining.is_zero() || delay >= remaining {
                            return Err(RetryFailure::Exhausted(error));
                        }
                    }

                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            },
        }
    }

    unreachable!("max_attempts is clamped to at least 1")
}

/// Returns `true` when `err` represents a transient transport or upstream availability error.
pub(crate) fn is_transient_mcp_error(err: &McpError) -> bool {
    matches!(classify_mcp_error(err), RetryDecision::Retry { .. })
}

/// Classifies an [`McpError`] for retry eligibility.
pub(super) fn classify_mcp_error(err: &McpError) -> RetryDecision {
    match err {
        McpError::Timeout { .. } => RetryDecision::Retry {
            retry_after_secs: None,
        },
        McpError::Http(reqwest_err) => classify_reqwest_error(reqwest_err),
        McpError::Initialize { source, .. } => classify_client_initialize_error(source),
        McpError::Service { source, .. } => classify_service_error(source),
        McpError::Spawn { .. }
        | McpError::InvalidHeader { .. }
        | McpError::CaCert { .. }
        | McpError::SecretFile { .. }
        | McpError::AuthCommand { .. }
        | McpError::InvalidToolArguments
        | McpError::PaginationLimitExceeded { .. }
        | McpError::PaginationCycle { .. }
        | McpError::Cancelled => RetryDecision::FailFast,
    }
}

/// Returns an actionable diagnostic hint for an HTTP MCP error, if one applies.
pub(super) fn http_diagnostic_hint(
    err: &McpError,
    server_name: &str,
    has_extra_ca_certs: bool,
) -> Option<String> {
    let facts = inspect_mcp_error(err);

    if facts.is_tls {
        return Some(if has_extra_ca_certs {
            "TLS verification failed. Verify that `extra_ca_certs` includes the server CA chain and matches the server hostname.".to_owned()
        } else {
            "TLS verification failed. Configure `extra_ca_certs` with your PEM CA bundle if this server uses a private CA.".to_owned()
        });
    }

    if facts.is_proxy {
        return Some(
            "HTTP proxy connection failed. Check `HTTP_PROXY` and `HTTPS_PROXY`, or set `no_proxy = true` for direct internal access.".to_owned(),
        );
    }

    match facts.http_status {
        Some(401 | 403) => {
            return Some(
                "Authentication failed. Check `headers`, `header_files`, `bearer_token_file`, or `auth_command` for this server.".to_owned(),
            );
        }
        Some(400 | 404) => {
            return Some(
                "The server rejected the endpoint or request. Verify the MCP Streamable HTTP `url` for this server.".to_owned(),
            );
        }
        _ => {}
    }

    if is_transient_mcp_error(err) {
        return Some(format!(
            "The server may be temporarily unavailable. Run `/mcp reconnect {server_name}` to retry."
        ));
    }

    None
}

#[derive(Debug, Clone, Copy, Default)]
struct HttpErrorFacts {
    is_tls: bool,
    is_proxy: bool,
    http_status: Option<u16>,
}

fn inspect_mcp_error(err: &McpError) -> HttpErrorFacts {
    match err {
        McpError::Http(reqwest_err) => inspect_reqwest_error(reqwest_err),
        McpError::Initialize { source, .. } => inspect_client_initialize_error(source),
        McpError::Service { source, .. } => match source.as_ref() {
            ServiceError::TransportSend(error) => inspect_dyn_error(error.error.as_ref()),
            _ => HttpErrorFacts::default(),
        },
        _ => HttpErrorFacts::default(),
    }
}

fn inspect_client_initialize_error(err: &ClientInitializeError) -> HttpErrorFacts {
    match err {
        ClientInitializeError::TransportError { error, .. } => {
            inspect_dyn_error(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            inspect_client_initialize_error(fallback)
        }
        _ => HttpErrorFacts::default(),
    }
}

fn inspect_dyn_error(err: &(dyn StdError + 'static)) -> HttpErrorFacts {
    let mut facts = HttpErrorFacts::default();
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return inspect_streamable_http_error(http_err);
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => inspect_streamable_http_error(error),
                _ => HttpErrorFacts::default(),
            };
        }
        if let Some(status_err) = node.downcast_ref::<HttpStatusError>() {
            facts.http_status = Some(status_err.status);
            facts.is_proxy |= status_err.status == 407;
            return facts;
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return inspect_reqwest_error(reqwest_err);
        }
        let message = node.to_string();
        facts.is_tls |= is_tls_message(&message);
        facts.is_proxy |= is_proxy_message(&message);
        current = node.source();
    }
    facts
}

fn inspect_streamable_http_error(err: &StreamableHttpError<reqwest::Error>) -> HttpErrorFacts {
    match err {
        StreamableHttpError::AuthRequired(_) => HttpErrorFacts {
            http_status: Some(401),
            ..HttpErrorFacts::default()
        },
        StreamableHttpError::InsufficientScope(_) => HttpErrorFacts {
            http_status: Some(403),
            ..HttpErrorFacts::default()
        },
        StreamableHttpError::HttpStatus(status_err) => HttpErrorFacts {
            is_tls: false,
            is_proxy: status_err.status == 407,
            http_status: Some(status_err.status),
        },
        StreamableHttpError::Client(reqwest_err) => inspect_reqwest_error(reqwest_err),
        StreamableHttpError::Io(io_err) => inspect_source_chain(Some(io_err)),
        StreamableHttpError::UnexpectedServerResponse(msg) => {
            let status = parse_leading_http_status(msg);
            HttpErrorFacts {
                is_tls: false,
                is_proxy: status == Some(407),
                http_status: status,
            }
        }
        _ => HttpErrorFacts::default(),
    }
}

fn inspect_reqwest_error(err: &reqwest::Error) -> HttpErrorFacts {
    // Walk only `err.source()` rather than `err.to_string()` so substrings inside the request URL
    // (such as `tls`, `proxy`, or port numbers) cannot trigger false-positive classification.
    let status = err.status().map(|code| code.as_u16());
    let mut facts = inspect_source_chain(err.source());
    facts.http_status = facts.http_status.or(status);
    facts.is_proxy |= status == Some(407);
    facts
}

fn inspect_source_chain(mut current: Option<&(dyn StdError + 'static)>) -> HttpErrorFacts {
    let mut facts = HttpErrorFacts::default();
    while let Some(node) = current {
        let message = node.to_string();
        facts.is_tls |= is_tls_message(&message);
        facts.is_proxy |= is_proxy_message(&message);
        current = node.source();
    }
    facts
}

fn classify_client_initialize_error(err: &ClientInitializeError) -> RetryDecision {
    match err {
        ClientInitializeError::ConnectionClosed(_) => RetryDecision::Retry {
            retry_after_secs: None,
        },
        ClientInitializeError::TransportError { error, .. } => {
            classify_dyn_error(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            classify_client_initialize_error(fallback)
        }
        _ => RetryDecision::FailFast,
    }
}

fn classify_service_error(err: &ServiceError) -> RetryDecision {
    match err {
        ServiceError::TransportClosed | ServiceError::Timeout { .. } => RetryDecision::Retry {
            retry_after_secs: None,
        },
        ServiceError::TransportSend(error) => classify_dyn_error(error.error.as_ref()),
        _ => RetryDecision::FailFast,
    }
}

fn classify_dyn_error(err: &(dyn StdError + 'static)) -> RetryDecision {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return classify_streamable_http_error(http_err);
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => classify_streamable_http_error(error),
                WorkerQuitReason::TransportClosed | WorkerQuitReason::IdleTimeout(_) => {
                    RetryDecision::Retry {
                        retry_after_secs: None,
                    }
                }
                _ => RetryDecision::FailFast,
            };
        }
        if let Some(status_err) = node.downcast_ref::<HttpStatusError>() {
            return classify_http_status_error(status_err);
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return classify_reqwest_error(reqwest_err);
        }
        if let Some(io_err) = node.downcast_ref::<io::Error>() {
            return classify_io_error(io_err);
        }
        current = node.source();
    }
    RetryDecision::FailFast
}

fn classify_streamable_http_error(err: &StreamableHttpError<reqwest::Error>) -> RetryDecision {
    match err {
        StreamableHttpError::HttpStatus(status_err) => classify_http_status_error(status_err),
        StreamableHttpError::Client(reqwest_err) => classify_reqwest_error(reqwest_err),
        StreamableHttpError::Io(io_err) => classify_io_error(io_err),
        StreamableHttpError::Sse(_)
        | StreamableHttpError::UnexpectedEndOfStream
        | StreamableHttpError::TransportChannelClosed
        | StreamableHttpError::SessionExpired
        | StreamableHttpError::ControlRequestTimeout => RetryDecision::Retry {
            retry_after_secs: None,
        },
        _ => RetryDecision::FailFast,
    }
}

fn classify_http_status_error(err: &HttpStatusError) -> RetryDecision {
    match err.status {
        429 | 502 | 503 | 504 => RetryDecision::Retry {
            retry_after_secs: parse_retry_after_secs(err.retry_after.as_deref()),
        },
        _ => RetryDecision::FailFast,
    }
}

fn classify_reqwest_error(err: &reqwest::Error) -> RetryDecision {
    // Check TLS failures before `is_connect()` because reqwest reports TLS handshake errors as
    // connect errors.
    if inspect_reqwest_error(err).is_tls {
        return RetryDecision::FailFast;
    }
    if let Some(status) = err.status() {
        return match status.as_u16() {
            429 | 502 | 503 | 504 => RetryDecision::Retry {
                retry_after_secs: None,
            },
            _ => RetryDecision::FailFast,
        };
    }
    if err.is_timeout() || err.is_connect() {
        return RetryDecision::Retry {
            retry_after_secs: None,
        };
    }
    let mut current: Option<&(dyn StdError + 'static)> = err.source();
    while let Some(node) = current {
        if let Some(io_err) = node.downcast_ref::<io::Error>() {
            return classify_io_error(io_err);
        }
        current = node.source();
    }
    RetryDecision::FailFast
}

fn classify_io_error(err: &io::Error) -> RetryDecision {
    if is_tls_message(&err.to_string()) {
        return RetryDecision::FailFast;
    }
    if matches!(
        err.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::NotConnected
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::AddrNotAvailable
    ) {
        RetryDecision::Retry {
            retry_after_secs: None,
        }
    } else {
        RetryDecision::FailFast
    }
}

fn parse_retry_after_secs(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
}

fn is_tls_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    TLS_ERROR_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn is_proxy_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    PROXY_ERROR_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn parse_leading_http_status(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("HTTP ")?;
    let digits = rest.get(..3)?;
    digits.parse::<u16>().ok()
}

#[cfg(test)]
mod tests {
    use std::any::TypeId;
    use std::borrow::Cow;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rmcp::model::{ErrorCode, ErrorData};
    use rmcp::transport::DynamicTransportError;
    use rmcp::transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn reconnect_policy_doubles_backoff_and_clamps_retry_after() {
        let policy = ReconnectPolicy {
            max_attempts: 4,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
        };

        assert_eq!(policy.delay_for_retry(0, None), Duration::from_millis(250));
        assert_eq!(policy.delay_for_retry(1, None), Duration::from_millis(500));
        assert_eq!(policy.delay_for_retry(2, None), Duration::from_secs(1));
        assert_eq!(policy.delay_for_retry(3, None), Duration::from_secs(2));
        assert_eq!(policy.delay_for_retry(10, None), Duration::from_secs(2));

        assert_eq!(
            policy.delay_for_retry(0, Some(1)),
            Duration::from_secs(1),
            "Retry-After larger than computed backoff takes effect"
        );
        assert_eq!(
            policy.delay_for_retry(0, Some(30)),
            Duration::from_secs(2),
            "Retry-After is clamped to max_backoff"
        );
        assert_eq!(
            policy.delay_for_retry(1, Some(0)),
            Duration::from_millis(500),
            "computed backoff is preserved when Retry-After is smaller"
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_recovers_after_transient_failures_with_paused_time() {
        tokio::time::pause();
        let policy = ReconnectPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();

        let attempts_ref = Arc::clone(&attempts);
        let value = retry_with_backoff(
            policy,
            None,
            &cancel,
            move |_idx| {
                let count = attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    if count < 2 {
                        Err("transient")
                    } else {
                        Ok("connected")
                    }
                }
            },
            |_| RetryDecision::Retry {
                retry_after_secs: None,
            },
        )
        .await
        .expect("third attempt should succeed");

        assert_eq!(value, "connected");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(750) && elapsed <= Duration::from_millis(760),
            "expected ~750ms of backoff (250ms + 500ms), got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_short_circuits_when_backoff_would_exceed_deadline() {
        tokio::time::pause();
        let policy = ReconnectPolicy {
            max_attempts: 4,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_millis(400);
        let attempts = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();

        let attempts_ref = Arc::clone(&attempts);
        let outcome = retry_with_backoff(
            policy,
            Some(deadline),
            &cancel,
            move |_idx| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>("transient") }
            },
            |_| RetryDecision::Retry {
                retry_after_secs: None,
            },
        )
        .await;

        assert!(matches!(outcome, Err(RetryFailure::Exhausted("transient"))));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn retry_with_backoff_cancels_during_backoff_sleep() {
        tokio::time::pause();
        let policy = ReconnectPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_clone.cancel();
        });

        let started = Instant::now();
        let outcome = retry_with_backoff(
            policy,
            None,
            &cancel,
            |_idx| async { Err::<(), _>("transient") },
            |_| RetryDecision::Retry {
                retry_after_secs: None,
            },
        )
        .await;
        canceller.await.expect("canceller task");

        assert!(matches!(outcome, Err(RetryFailure::Cancelled)));
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed <= Duration::from_millis(110),
            "expected cancellation after ~100ms, got {elapsed:?}"
        );
    }

    #[test]
    fn classify_mcp_error_distinguishes_transient_and_fail_fast_errors() {
        assert_eq!(
            classify_mcp_error(&McpError::Timeout {
                method: "initialize".to_owned(),
                timeout_ms: 1000,
                stderr_tail: None,
            }),
            RetryDecision::Retry {
                retry_after_secs: None
            }
        );

        let status_429 = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
            HttpStatusError::new(429, Some("2".to_owned())),
        ));
        assert_eq!(
            classify_mcp_error(&status_429),
            RetryDecision::Retry {
                retry_after_secs: Some(2)
            }
        );

        for status in [502, 503, 504] {
            let err = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
                HttpStatusError::new(status, None),
            ));
            assert_eq!(
                classify_mcp_error(&err),
                RetryDecision::Retry {
                    retry_after_secs: None
                },
                "HTTP {status} should be retryable"
            );
        }

        let transient_cases = [
            init_transport_error(StreamableHttpError::<reqwest::Error>::UnexpectedEndOfStream),
            init_transport_error(StreamableHttpError::<reqwest::Error>::TransportChannelClosed),
            init_transport_error(StreamableHttpError::<reqwest::Error>::SessionExpired),
            init_transport_error(StreamableHttpError::<reqwest::Error>::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "reset by peer",
            ))),
            McpError::Initialize {
                source: Box::new(ClientInitializeError::ConnectionClosed("closed".to_owned())),
                stderr_tail: None,
                hint: None,
            },
            McpError::Service {
                source: Box::new(ServiceError::TransportClosed),
                hint: None,
            },
        ];
        for err in transient_cases {
            assert!(
                is_transient_mcp_error(&err),
                "expected transient classification for `{err}`"
            );
        }
    }

    #[test]
    fn classify_mcp_error_marks_permanent_and_auth_failures_fail_fast() {
        for status in [400, 401, 403, 404, 500] {
            let err = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
                HttpStatusError::new(status, None),
            ));
            assert_eq!(
                classify_mcp_error(&err),
                RetryDecision::FailFast,
                "HTTP {status} should fail fast"
            );
        }

        let fail_fast_cases = [
            init_transport_error(StreamableHttpError::<reqwest::Error>::AuthRequired(
                AuthRequiredError::new("Bearer realm=\"mcp\"".to_owned()),
            )),
            init_transport_error(StreamableHttpError::<reqwest::Error>::InsufficientScope(
                InsufficientScopeError::new("Bearer scope=\"read\"".to_owned(), None),
            )),
            init_transport_error(
                StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(Cow::Borrowed(
                    "HTTP 404 Not Found: missing",
                )),
            ),
            init_transport_error(StreamableHttpError::<reqwest::Error>::Io(io::Error::other(
                "invalid peer certificate: UnknownIssuer",
            ))),
            McpError::Initialize {
                source: Box::new(ClientInitializeError::JsonRpcError(ErrorData::new(
                    ErrorCode::INVALID_PARAMS,
                    "bad params",
                    None,
                ))),
                stderr_tail: None,
                hint: None,
            },
            McpError::PaginationLimitExceeded {
                server: "docs".to_owned(),
                method: "tools/list",
                max_pages: 64,
            },
            McpError::PaginationCycle {
                server: "docs".to_owned(),
                method: "tools/list",
                cursor: "c1".to_owned(),
                page: 2,
            },
            McpError::Cancelled,
        ];
        for err in fail_fast_cases {
            assert!(
                !is_transient_mcp_error(&err),
                "expected fail-fast classification for `{err}`"
            );
        }
    }

    #[tokio::test]
    async fn reqwest_url_substrings_do_not_trigger_false_tls_or_proxy_classification() {
        // Bind and immediately drop a local listener so a request to a URL containing `tls`,
        // `proxy`, and `407` fails with connection refused.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let url = format!("http://127.0.0.1:{port}/tls-proxy-407/mcp");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build client");
        let reqwest_err = client
            .post(&url)
            .send()
            .await
            .expect_err("closed port should fail");

        let mcp_err = init_transport_error(StreamableHttpError::Client(reqwest_err));
        assert!(
            is_transient_mcp_error(&mcp_err),
            "connection refused to URL containing tls/proxy/407 must remain transient"
        );
        let hint = http_diagnostic_hint(&mcp_err, "edge", false).expect("transient hint");
        assert!(
            hint.contains("/mcp reconnect edge"),
            "expected reconnect hint instead of TLS/proxy hint: {hint}"
        );
        assert!(!hint.contains("extra_ca_certs"));
        assert!(!hint.contains("no_proxy"));
    }

    #[test]
    fn http_diagnostic_hint_produces_actionable_guidance_without_semicolons() {
        let tls_err = init_transport_error(StreamableHttpError::<reqwest::Error>::Io(
            io::Error::other("invalid peer certificate: UnknownIssuer"),
        ));
        let tls_without_ca =
            http_diagnostic_hint(&tls_err, "corp", false).expect("tls hint without ca");
        assert!(tls_without_ca.contains("extra_ca_certs"));
        assert!(tls_without_ca.contains("Configure"));
        let tls_with_ca = http_diagnostic_hint(&tls_err, "corp", true).expect("tls hint with ca");
        assert!(tls_with_ca.contains("extra_ca_certs"));
        assert!(tls_with_ca.contains("Verify"));
        assert_ne!(tls_without_ca, tls_with_ca);

        let proxy_err = init_transport_error(StreamableHttpError::<reqwest::Error>::Io(
            io::Error::other("proxy connect failed"),
        ));
        let proxy_hint = http_diagnostic_hint(&proxy_err, "corp", false).expect("proxy hint");
        assert!(proxy_hint.contains("no_proxy = true"));
        assert!(proxy_hint.contains("HTTP_PROXY"));
        assert!(proxy_hint.contains("HTTPS_PROXY"));

        let auth_err = init_transport_error(StreamableHttpError::<reqwest::Error>::AuthRequired(
            AuthRequiredError::new("Bearer".to_owned()),
        ));
        let auth_hint = http_diagnostic_hint(&auth_err, "corp", false).expect("auth hint");
        assert!(auth_hint.contains("headers"));
        assert!(auth_hint.contains("header_files"));
        assert!(auth_hint.contains("bearer_token_file"));
        assert!(auth_hint.contains("auth_command"));

        let not_found_err = init_transport_error(
            StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(Cow::Borrowed(
                "HTTP 404 Not Found: missing",
            )),
        );
        let not_found_hint = http_diagnostic_hint(&not_found_err, "corp", false).expect("404 hint");
        assert!(not_found_hint.contains("url"));

        let transient_err = init_transport_error(
            StreamableHttpError::<reqwest::Error>::HttpStatus(HttpStatusError::new(503, None)),
        );
        let transient_hint =
            http_diagnostic_hint(&transient_err, "corp", false).expect("transient hint");
        assert!(transient_hint.contains("/mcp reconnect corp"));

        for hint in [
            tls_without_ca,
            tls_with_ca,
            proxy_hint,
            auth_hint,
            not_found_hint,
            transient_hint,
        ] {
            assert!(!hint.contains(';'), "hint must not contain `;`: {hint}");
            assert!(!hint.contains('—'), "hint must not contain `—`: {hint}");
            assert!(!hint.contains("--"), "hint must not contain `--`: {hint}");
        }
    }

    fn init_transport_error(err: StreamableHttpError<reqwest::Error>) -> McpError {
        McpError::Initialize {
            source: Box::new(ClientInitializeError::TransportError {
                error: DynamicTransportError::from_parts(
                    "streamable-http",
                    TypeId::of::<StreamableHttpError<reqwest::Error>>(),
                    Box::new(err),
                ),
                context: Cow::Borrowed("send initialize request"),
            }),
            stderr_tail: None,
            hint: None,
        }
    }

    fn init_dyn_error<E: StdError + Send + Sync + 'static>(err: E) -> McpError {
        McpError::Initialize {
            source: Box::new(ClientInitializeError::TransportError {
                error: DynamicTransportError::from_parts(
                    "streamable-http",
                    TypeId::of::<E>(),
                    Box::new(err),
                ),
                context: Cow::Borrowed("send initialize request"),
            }),
            stderr_tail: None,
            hint: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_handles_pre_cancelled_token_and_attempt_exhaustion() {
        let policy = ReconnectPolicy {
            max_attempts: 2,
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_secs(1),
        };

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let pre_cancel_attempts = Arc::new(AtomicUsize::new(0));
        let pre_cancel_attempts_ref = Arc::clone(&pre_cancel_attempts);
        let pre_cancel_res: Result<(), RetryFailure<&str>> = retry_with_backoff(
            policy,
            None,
            &cancelled,
            |_| {
                pre_cancel_attempts_ref.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            |_| RetryDecision::FailFast,
        )
        .await;
        assert!(matches!(pre_cancel_res, Err(RetryFailure::Cancelled)));
        assert_eq!(pre_cancel_attempts.load(Ordering::SeqCst), 0);

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let exhausted_res: Result<(), RetryFailure<usize>> = retry_with_backoff(
            policy,
            None,
            &CancellationToken::new(),
            |idx| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move { Err(idx) }
            },
            |_| RetryDecision::Retry {
                retry_after_secs: None,
            },
        )
        .await;
        assert!(matches!(exhausted_res, Err(RetryFailure::Exhausted(1))));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    fn assert_error_classification_cases(
        cases: Vec<(&str, McpError, RetryDecision, Option<&str>)>,
    ) {
        for (label, err, expected_decision, expected_hint) in cases {
            assert_eq!(classify_mcp_error(&err), expected_decision, "{label}");
            let hint = http_diagnostic_hint(&err, "edge", false);
            match expected_hint {
                Some(needle) => assert!(
                    hint.as_deref().is_some_and(|h| h.contains(needle)),
                    "{label}: expected hint containing `{needle}`, got {hint:?}"
                ),
                None => assert_eq!(hint, None, "{label}: expected no hint"),
            }
        }
    }

    #[test]
    fn classify_and_inspect_worker_quit_errors() {
        assert_error_classification_cases(vec![
            (
                "worker_fatal_503",
                init_dyn_error(WorkerQuitReason::Fatal {
                    error: StreamableHttpError::<reqwest::Error>::HttpStatus(HttpStatusError::new(
                        503, None,
                    )),
                    context: Cow::Borrowed("worker"),
                }),
                RetryDecision::Retry {
                    retry_after_secs: None,
                },
                Some("/mcp reconnect edge"),
            ),
            (
                "worker_fatal_401",
                init_dyn_error(WorkerQuitReason::Fatal {
                    error: StreamableHttpError::<reqwest::Error>::AuthRequired(
                        AuthRequiredError::new("Bearer".to_owned()),
                    ),
                    context: Cow::Borrowed("worker"),
                }),
                RetryDecision::FailFast,
                Some("Authentication failed"),
            ),
            (
                "worker_transport_closed",
                init_dyn_error(
                    WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::TransportClosed,
                ),
                RetryDecision::Retry {
                    retry_after_secs: None,
                },
                Some("/mcp reconnect edge"),
            ),
            (
                "worker_idle_timeout",
                init_dyn_error(
                    WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::IdleTimeout(
                        Duration::from_secs(30),
                    ),
                ),
                RetryDecision::Retry {
                    retry_after_secs: None,
                },
                Some("/mcp reconnect edge"),
            ),
            (
                "worker_cancelled",
                init_dyn_error(WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::Cancelled),
                RetryDecision::FailFast,
                None,
            ),
        ]);
    }

    #[test]
    fn classify_and_inspect_dyn_status_io_and_fallback_errors() {
        assert_error_classification_cases(vec![
            (
                "bare_http_status_407_proxy",
                init_dyn_error(HttpStatusError::new(407, None)),
                RetryDecision::FailFast,
                Some("HTTP proxy connection failed"),
            ),
            (
                "bare_http_status_429_retry_after",
                init_dyn_error(HttpStatusError::new(429, Some("3".to_owned()))),
                RetryDecision::Retry {
                    retry_after_secs: Some(3),
                },
                Some("/mcp reconnect edge"),
            ),
            (
                "bare_io_permission_denied",
                init_dyn_error(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                RetryDecision::FailFast,
                None,
            ),
            (
                "bare_io_tls_message",
                init_dyn_error(io::Error::other("unknown ca certificate")),
                RetryDecision::FailFast,
                Some("extra_ca_certs"),
            ),
            (
                "legacy_fallback_failed_recurses",
                McpError::Initialize {
                    source: Box::new(ClientInitializeError::LegacyFallbackFailed {
                        discover: Box::new(ClientInitializeError::Cancelled),
                        fallback: Box::new(ClientInitializeError::TransportError {
                            error: DynamicTransportError::from_parts(
                                "streamable-http",
                                TypeId::of::<HttpStatusError>(),
                                Box::new(HttpStatusError::new(404, None)),
                            ),
                            context: Cow::Borrowed("fallback"),
                        }),
                    }),
                    stderr_tail: None,
                    hint: None,
                },
                RetryDecision::FailFast,
                Some("Verify the MCP Streamable HTTP `url`"),
            ),
            (
                "service_other_fail_fast_no_hint",
                McpError::Service {
                    source: Box::new(ServiceError::McpError(ErrorData::internal_error(
                        "boom", None,
                    ))),
                    hint: None,
                },
                RetryDecision::FailFast,
                None,
            ),
        ]);
    }

    #[tokio::test]
    async fn classify_and_inspect_direct_http_reqwest_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/transient"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/missing"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build client");

        let err_503 = McpError::Http(
            client
                .get(format!("{}/transient", server.uri()))
                .send()
                .await
                .expect("503 response")
                .error_for_status()
                .expect_err("503 error"),
        );
        assert_eq!(
            classify_mcp_error(&err_503),
            RetryDecision::Retry {
                retry_after_secs: None
            }
        );
        assert!(
            http_diagnostic_hint(&err_503, "edge", false)
                .as_deref()
                .is_some_and(|h| h.contains("/mcp reconnect edge"))
        );

        let err_404 = McpError::Http(
            client
                .get(format!("{}/missing", server.uri()))
                .send()
                .await
                .expect("404 response")
                .error_for_status()
                .expect_err("404 error"),
        );
        assert_eq!(classify_mcp_error(&err_404), RetryDecision::FailFast);
        assert!(
            http_diagnostic_hint(&err_404, "edge", false)
                .as_deref()
                .is_some_and(|h| h.contains("Verify the MCP Streamable HTTP `url`"))
        );
    }
}
