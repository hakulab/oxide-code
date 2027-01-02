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
    analyze_mcp_error(err).retry
}

/// Returns an actionable diagnostic hint for an HTTP MCP error, if one applies.
pub(super) fn http_diagnostic_hint(
    err: &McpError,
    server_name: &str,
    has_extra_ca_certs: bool,
) -> Option<String> {
    let analysis = analyze_mcp_error(err);

    if analysis.is_tls {
        return Some(if has_extra_ca_certs {
            "TLS verification failed. Verify that `extra_ca_certs` includes the server CA chain and matches the server hostname.".to_owned()
        } else {
            "TLS verification failed. Configure `extra_ca_certs` with your PEM CA bundle if this server uses a private CA.".to_owned()
        });
    }

    if analysis.is_proxy {
        return Some(
            "HTTP proxy connection failed. Check `HTTP_PROXY` and `HTTPS_PROXY`, or set `no_proxy = true` for direct internal access.".to_owned(),
        );
    }

    match analysis.http_status {
        Some(401 | 403) => {
            return Some(format!(
                "Authentication failed. Check `headers`, `header_files`, `bearer_token_file`, `auth_command`, or run `/mcp auth {server_name}`."
            ));
        }
        Some(400 | 404) => {
            return Some(
                "The server rejected the endpoint or request. Verify the MCP Streamable HTTP `url` for this server.".to_owned(),
            );
        }
        _ => {}
    }

    if matches!(analysis.retry, RetryDecision::Retry { .. }) {
        return Some(format!(
            "The server may be temporarily unavailable. Run `/mcp reconnect {server_name}` to retry."
        ));
    }

    None
}

#[derive(Debug, Clone, Copy)]
struct McpErrorAnalysis {
    retry: RetryDecision,
    is_tls: bool,
    is_proxy: bool,
    http_status: Option<u16>,
}

impl Default for McpErrorAnalysis {
    fn default() -> Self {
        Self {
            retry: RetryDecision::FailFast,
            is_tls: false,
            is_proxy: false,
            http_status: None,
        }
    }
}

impl McpErrorAnalysis {
    const fn retry_now() -> Self {
        Self {
            retry: RetryDecision::Retry {
                retry_after_secs: None,
            },
            is_tls: false,
            is_proxy: false,
            http_status: None,
        }
    }
}

fn analyze_mcp_error(err: &McpError) -> McpErrorAnalysis {
    match err {
        McpError::Timeout { .. } => McpErrorAnalysis::retry_now(),
        McpError::Http(reqwest_err) => analyze_reqwest_error(reqwest_err),
        McpError::Initialize { source, .. } => analyze_client_initialize_error(source),
        McpError::Service { source, .. } => analyze_service_error(source),
        McpError::Spawn { .. }
        | McpError::InvalidHeader { .. }
        | McpError::CaCert { .. }
        | McpError::SecretFile { .. }
        | McpError::AuthCommand { .. }
        | McpError::EnvCommand { .. }
        | McpError::AuthRequired { .. }
        | McpError::InvalidToolArguments
        | McpError::PaginationLimitExceeded { .. }
        | McpError::PaginationCycle { .. }
        | McpError::Cancelled => McpErrorAnalysis::default(),
    }
}

fn analyze_client_initialize_error(err: &ClientInitializeError) -> McpErrorAnalysis {
    match err {
        ClientInitializeError::ConnectionClosed(_) => McpErrorAnalysis::retry_now(),
        ClientInitializeError::TransportError { error, .. } => {
            analyze_dyn_error(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            analyze_client_initialize_error(fallback)
        }
        _ => McpErrorAnalysis::default(),
    }
}

fn analyze_service_error(err: &ServiceError) -> McpErrorAnalysis {
    match err {
        ServiceError::TransportClosed | ServiceError::Timeout { .. } => {
            McpErrorAnalysis::retry_now()
        }
        ServiceError::TransportSend(error) => analyze_dyn_error(error.error.as_ref()),
        _ => McpErrorAnalysis::default(),
    }
}

fn analyze_dyn_error(err: &(dyn StdError + 'static)) -> McpErrorAnalysis {
    let mut analysis = McpErrorAnalysis::default();
    let mut io_retry = None;
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(http_err) = node.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return analyze_streamable_http_error(http_err);
        }
        if let Some(worker_err) =
            node.downcast_ref::<WorkerQuitReason<StreamableHttpError<reqwest::Error>>>()
        {
            return match worker_err {
                WorkerQuitReason::Fatal { error, .. } => analyze_streamable_http_error(error),
                WorkerQuitReason::TransportClosed | WorkerQuitReason::IdleTimeout(_) => {
                    McpErrorAnalysis::retry_now()
                }
                _ => McpErrorAnalysis::default(),
            };
        }
        if let Some(status_err) = node.downcast_ref::<HttpStatusError>() {
            analysis.http_status = Some(status_err.status);
            analysis.is_proxy |= status_err.status == 407;
            analysis.retry = classify_http_status_error(status_err);
            return analysis;
        }
        if let Some(reqwest_err) = node.downcast_ref::<reqwest::Error>() {
            return analyze_reqwest_error(reqwest_err);
        }
        if io_retry.is_none()
            && let Some(io_err) = node.downcast_ref::<io::Error>()
        {
            io_retry = Some(classify_io_error(io_err));
        }
        let message = node.to_string();
        analysis.is_tls |= is_tls_message(&message);
        analysis.is_proxy |= is_proxy_message(&message);
        current = node.source();
    }
    if let Some(retry) = io_retry {
        analysis.retry = retry;
    }
    analysis
}

fn analyze_streamable_http_error(err: &StreamableHttpError<reqwest::Error>) -> McpErrorAnalysis {
    match err {
        StreamableHttpError::AuthRequired(_) => McpErrorAnalysis {
            http_status: Some(401),
            ..McpErrorAnalysis::default()
        },
        StreamableHttpError::InsufficientScope(_) => McpErrorAnalysis {
            http_status: Some(403),
            ..McpErrorAnalysis::default()
        },
        StreamableHttpError::HttpStatus(status_err) => McpErrorAnalysis {
            retry: classify_http_status_error(status_err),
            is_tls: false,
            is_proxy: status_err.status == 407,
            http_status: Some(status_err.status),
        },
        StreamableHttpError::Client(reqwest_err) => analyze_reqwest_error(reqwest_err),
        StreamableHttpError::Io(io_err) => {
            let (is_tls, is_proxy, io_retry) = scan_source_chain(Some(io_err));
            McpErrorAnalysis {
                retry: io_retry.unwrap_or(RetryDecision::FailFast),
                is_tls,
                is_proxy,
                http_status: None,
            }
        }
        StreamableHttpError::UnexpectedServerResponse(msg) => {
            let status = parse_leading_http_status(msg);
            McpErrorAnalysis {
                is_proxy: status == Some(407),
                http_status: status,
                ..McpErrorAnalysis::default()
            }
        }
        StreamableHttpError::Sse(_)
        | StreamableHttpError::UnexpectedEndOfStream
        | StreamableHttpError::TransportChannelClosed
        | StreamableHttpError::SessionExpired
        | StreamableHttpError::ControlRequestTimeout => McpErrorAnalysis::retry_now(),
        _ => McpErrorAnalysis::default(),
    }
}

fn analyze_reqwest_error(err: &reqwest::Error) -> McpErrorAnalysis {
    // Walk only `err.source()` rather than `err.to_string()` so substrings inside the request URL
    // (such as `tls`, `proxy`, or port numbers) cannot trigger false-positive classification.
    let status = err.status().map(|code| code.as_u16());
    let (is_tls, source_proxy, io_retry) = scan_source_chain(err.source());

    // Check TLS failures before `is_connect()` because reqwest reports TLS handshake errors as
    // connect errors.
    let retry = if is_tls {
        RetryDecision::FailFast
    } else if let Some(code) = status {
        match code {
            429 | 502 | 503 | 504 => RetryDecision::Retry {
                retry_after_secs: None,
            },
            _ => RetryDecision::FailFast,
        }
    } else if err.is_timeout() || err.is_connect() {
        RetryDecision::Retry {
            retry_after_secs: None,
        }
    } else {
        io_retry.unwrap_or(RetryDecision::FailFast)
    };

    McpErrorAnalysis {
        retry,
        is_tls,
        is_proxy: source_proxy || status == Some(407),
        http_status: status,
    }
}

fn scan_source_chain(
    mut current: Option<&(dyn StdError + 'static)>,
) -> (bool, bool, Option<RetryDecision>) {
    let mut is_tls = false;
    let mut is_proxy = false;
    let mut io_retry = None;
    while let Some(node) = current {
        if io_retry.is_none()
            && let Some(io_err) = node.downcast_ref::<io::Error>()
        {
            io_retry = Some(classify_io_error(io_err));
        }
        let message = node.to_string();
        is_tls |= is_tls_message(&message);
        is_proxy |= is_proxy_message(&message);
        current = node.source();
    }
    (is_tls, is_proxy, io_retry)
}

fn classify_http_status_error(err: &HttpStatusError) -> RetryDecision {
    match err.status {
        429 | 502 | 503 | 504 => RetryDecision::Retry {
            retry_after_secs: parse_retry_after_secs(err.retry_after.as_deref()),
        },
        _ => RetryDecision::FailFast,
    }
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
mod tests;
