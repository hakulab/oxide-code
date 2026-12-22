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

const PROXY_ERROR_MARKERS: [&str; 4] = ["proxy", "tunnel", "socks", "407"];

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
    Exhausted {
        /// Last error observed from `attempt`.
        error: E,
        /// Total attempts executed (at least 1).
        #[cfg_attr(not(test), expect(dead_code, reason = "inspected by unit tests"))]
        attempts: usize,
        /// Whether the final error was classified as transient.
        #[cfg_attr(not(test), expect(dead_code, reason = "inspected by unit tests"))]
        was_transient: bool,
    },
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
                RetryDecision::FailFast => {
                    return Err(RetryFailure::Exhausted {
                        error,
                        attempts: attempt_idx + 1,
                        was_transient: false,
                    });
                }

                RetryDecision::Retry { retry_after_secs } => {
                    if attempt_idx + 1 >= max_attempts {
                        return Err(RetryFailure::Exhausted {
                            error,
                            attempts: attempt_idx + 1,
                            was_transient: true,
                        });
                    }

                    let delay = policy.delay_for_retry(attempt_idx, retry_after_secs);
                    if let Some(limit) = deadline {
                        let remaining = limit.saturating_duration_since(Instant::now());
                        if remaining.is_zero() || delay >= remaining {
                            return Err(RetryFailure::Exhausted {
                                error,
                                attempts: attempt_idx + 1,
                                was_transient: true,
                            });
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
    if contains_tls_error_in_mcp(err) {
        return Some(if has_extra_ca_certs {
            "TLS verification failed. Verify that `extra_ca_certs` includes the server CA chain and matches the server hostname.".to_owned()
        } else {
            "TLS verification failed. Configure `extra_ca_certs` with your PEM CA bundle if this server uses a private CA.".to_owned()
        });
    }

    if contains_proxy_error_in_mcp(err) {
        return Some(
            "HTTP proxy connection failed. Check `HTTP_PROXY` and `HTTPS_PROXY`, or set `no_proxy = true` for direct internal access.".to_owned(),
        );
    }

    match extract_http_status_in_mcp(err) {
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
    if is_tls_error(err) {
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

fn is_tls_error(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if is_tls_message(&node.to_string()) {
            return true;
        }
        current = node.source();
    }
    false
}

fn is_tls_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    TLS_ERROR_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn is_proxy_error(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        let lower = node.to_string().to_ascii_lowercase();
        if PROXY_ERROR_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return true;
        }
        current = node.source();
    }
    false
}

fn contains_tls_error_in_mcp(err: &McpError) -> bool {
    match err {
        McpError::Http(reqwest_err) => is_tls_error(reqwest_err),
        McpError::Initialize { source, .. } => contains_tls_in_init(source),
        McpError::Service { source, .. } => match source.as_ref() {
            ServiceError::TransportSend(error) => contains_tls_in_dyn(error.error.as_ref()),
            _ => false,
        },
        _ => false,
    }
}

fn contains_tls_in_init(err: &ClientInitializeError) -> bool {
    match err {
        ClientInitializeError::TransportError { error, .. } => {
            contains_tls_in_dyn(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            contains_tls_in_init(fallback)
        }
        _ => false,
    }
}

fn contains_tls_in_dyn(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return match http_err {
                StreamableHttpError::Client(reqwest_err) => is_tls_error(reqwest_err),
                StreamableHttpError::Io(io_err) => is_tls_error(io_err),
                _ => false,
            };
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => contains_tls_in_dyn(error),
                _ => false,
            };
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return is_tls_error(reqwest_err);
        }
        if is_tls_message(&node.to_string()) {
            return true;
        }
        current = node.source();
    }
    false
}

fn contains_proxy_error_in_mcp(err: &McpError) -> bool {
    match err {
        McpError::Http(reqwest_err) => is_proxy_error(reqwest_err),
        McpError::Initialize { source, .. } => contains_proxy_in_init(source),
        McpError::Service { source, .. } => match source.as_ref() {
            ServiceError::TransportSend(error) => contains_proxy_in_dyn(error.error.as_ref()),
            _ => false,
        },
        _ => false,
    }
}

fn contains_proxy_in_init(err: &ClientInitializeError) -> bool {
    match err {
        ClientInitializeError::TransportError { error, .. } => {
            contains_proxy_in_dyn(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            contains_proxy_in_init(fallback)
        }
        _ => false,
    }
}

fn contains_proxy_in_dyn(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return match http_err {
                StreamableHttpError::Client(reqwest_err) => is_proxy_error(reqwest_err),
                StreamableHttpError::Io(io_err) => is_proxy_error(io_err),
                _ => false,
            };
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => contains_proxy_in_dyn(error),
                _ => false,
            };
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return is_proxy_error(reqwest_err);
        }
        if is_proxy_error(node) {
            return true;
        }
        current = node.source();
    }
    false
}

fn extract_http_status_in_mcp(err: &McpError) -> Option<u16> {
    match err {
        McpError::Http(reqwest_err) => reqwest_err.status().map(|status| status.as_u16()),
        McpError::Initialize { source, .. } => extract_http_status_in_init(source),
        McpError::Service { source, .. } => match source.as_ref() {
            ServiceError::TransportSend(error) => extract_http_status_in_dyn(error.error.as_ref()),
            _ => None,
        },
        _ => None,
    }
}

fn extract_http_status_in_init(err: &ClientInitializeError) -> Option<u16> {
    match err {
        ClientInitializeError::TransportError { error, .. } => {
            extract_http_status_in_dyn(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            extract_http_status_in_init(fallback)
        }
        _ => None,
    }
}

fn extract_http_status_in_dyn(err: &(dyn StdError + 'static)) -> Option<u16> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return extract_http_status_in_streamable(http_err);
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => extract_http_status_in_streamable(error),
                _ => None,
            };
        }
        if let Some(status_err) = node.downcast_ref::<HttpStatusError>() {
            return Some(status_err.status);
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return reqwest_err.status().map(|status| status.as_u16());
        }
        current = node.source();
    }
    None
}

fn extract_http_status_in_streamable(err: &StreamableHttpError<reqwest::Error>) -> Option<u16> {
    match err {
        StreamableHttpError::AuthRequired(_) => Some(401),
        StreamableHttpError::InsufficientScope(_) => Some(403),
        StreamableHttpError::HttpStatus(status_err) => Some(status_err.status),
        StreamableHttpError::Client(reqwest_err) => {
            reqwest_err.status().map(|status| status.as_u16())
        }
        StreamableHttpError::UnexpectedServerResponse(msg) => parse_leading_http_status(msg),
        _ => None,
    }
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

        assert!(matches!(
            outcome,
            Err(RetryFailure::Exhausted {
                error: "transient",
                attempts: 1,
                was_transient: true,
            })
        ));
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
}
