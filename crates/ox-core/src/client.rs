//! Streaming LLM wire trait, request / event types, and shared HTTP client builder.

pub mod anthropic;
pub mod google;
pub mod openai;

use std::collections::VecDeque;
use std::fmt;
use std::ops::AddAssign;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use eventsource_stream::{EventStreamError, Eventsource as _};
use futures_util::{Stream, StreamExt as _, stream};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::config::{ConfigError, ProviderConfig};
use crate::message::{Message, ToolSpec};

/// Errors produced while building a client or streaming a response.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Configuration or credential resolution failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Underlying HTTP transport error.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    /// Server returned a non-success HTTP status.
    #[error("provider returned HTTP {status}: {body}")]
    HttpStatus {
        /// Numeric HTTP status code.
        status: u16,
        /// Response body text.
        body: String,
    },
    /// Failed to parse an HTTP header name or value.
    #[error("invalid HTTP header `{name}`: {message}")]
    InvalidHeader {
        /// Header name.
        name: String,
        /// Validation error detail.
        message: String,
    },
    /// Failed to load an extra CA certificate file.
    #[error("failed to load CA certificate {path}: {message}")]
    CaCert {
        /// Certificate file path.
        path: PathBuf,
        /// Error detail.
        message: String,
    },
    /// Failed to decode or parse an SSE event payload.
    #[error("stream parse error: {0}")]
    StreamParse(String),
    /// Request contained a content block not supported by this provider wire.
    #[error("unsupported content block: {0}")]
    UnsupportedContent(String),
}

/// Reason a model stopped generating tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// Normal completion.
    EndTurn,
    /// Reached the configured output token limit.
    MaxTokens,
    /// Stopped to emit one or more tool calls.
    ToolUse,
    /// Matched a stop sequence.
    StopSequence,
    /// Provider-specific or unrecognized finish reason.
    Other(String),
}

/// Token accounting reported by a provider.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Input / prompt tokens consumed.
    pub input_tokens: u64,
    /// Output / candidate tokens generated.
    pub output_tokens: u64,
    /// Reasoning / thought tokens generated, if reported separately.
    pub reasoning_tokens: u64,
    /// Prompt tokens served from provider cache, if reported.
    pub cache_read_tokens: u64,
    /// Prompt tokens written into provider cache, if reported.
    pub cache_write_tokens: u64,
}

impl Usage {
    /// Returns the total context fill represented by this turn's token usage
    /// (`input + cache_read + cache_write + output`, saturating on overflow).
    pub fn context_fill(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.output_tokens)
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens += rhs.input_tokens;
        self.output_tokens += rhs.output_tokens;
        self.reasoning_tokens += rhs.reasoning_tokens;
        self.cache_read_tokens += rhs.cache_read_tokens;
        self.cache_write_tokens += rhs.cache_write_tokens;
    }
}

/// Wire-neutral reasoning effort level requested from a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Disable reasoning / thinking.
    Off,
    /// Minimal reasoning budget for ultra-fast responses.
    Minimal,
    /// Low reasoning budget for fast responses.
    Low,
    /// Balanced reasoning budget.
    Medium,
    /// Deep reasoning budget.
    High,
    /// Extra-high reasoning budget.
    Xhigh,
    /// Maximum reasoning budget supported by the provider.
    Max,
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        };
        f.write_str(label)
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(format!(
                "invalid reasoning effort `{other}`: expected one of off, minimal, low, medium, high, xhigh, max"
            )),
        }
    }
}

/// Incremental event emitted by a streaming [`Wire`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseEvent {
    /// Incremental plain text output.
    TextDelta(String),
    /// Incremental reasoning text with an optional replay signature.
    ReasoningDelta {
        /// Reasoning text chunk.
        text: String,
        /// Optional opaque signature for multi-turn replay.
        signature: Option<String>,
    },
    /// Opaque or redacted reasoning payload to preserve verbatim for multi-turn replay.
    RedactedReasoning(String),
    /// A complete tool call emitted by the model.
    ToolCall {
        /// Call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// Parsed JSON arguments.
        arguments: Value,
        /// Optional opaque signature required to replay the tool call on subsequent turns.
        thought_signature: Option<String>,
    },
    /// Token usage update.
    Usage(Usage),
    /// End-of-stream marker with stop reason.
    Done(StopReason),
}

/// Wire-neutral completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Wire model identifier.
    pub model: String,
    /// Optional system instruction.
    pub system: Option<String>,
    /// Conversation history.
    pub messages: Vec<Message>,
    /// Available tools.
    pub tools: Vec<ToolSpec>,
    /// Optional maximum output tokens.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Boxed stream of [`ResponseEvent`] items.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<ResponseEvent, ClientError>> + Send>>;

/// Wire protocol abstraction for streaming LLM completions.
#[async_trait]
pub trait Wire: Send + Sync {
    /// Sends `req` and returns a stream of wire-neutral [`ResponseEvent`] items.
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError>;
}

/// Builds a [`reqwest::Client`] honoring `timeout_ms`, `extra_ca_certs`, `no_proxy`, and
/// `extra_headers`.
pub fn build_http_client(config: &ProviderConfig) -> Result<reqwest::Client, ClientError> {
    let mut builder = reqwest::Client::builder().connect_timeout(DEFAULT_CONNECT_TIMEOUT);

    if let Some(timeout_ms) = config.timeout_ms {
        let timeout = Duration::from_millis(timeout_ms);
        builder = builder
            .timeout(timeout)
            .connect_timeout(timeout.min(DEFAULT_CONNECT_TIMEOUT));
    }

    if config.no_proxy {
        builder = builder.no_proxy();
    }

    let mut extra_certs = Vec::new();
    for cert_path in &config.extra_ca_certs {
        let pem = std::fs::read(cert_path).map_err(|err| ClientError::CaCert {
            path: cert_path.clone(),
            message: err.to_string(),
        })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| ClientError::CaCert {
                path: cert_path.clone(),
                message: err.to_string(),
            })?;
        extra_certs.extend(certs);
    }
    if !extra_certs.is_empty() {
        builder = builder.tls_certs_only(extra_certs);
    }

    if !config.extra_headers.is_empty() {
        let mut headers = HeaderMap::new();
        for (name, value) in &config.extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                ClientError::InvalidHeader {
                    name: name.clone(),
                    message: err.to_string(),
                }
            })?;
            let header_value = header_value(name, value)?;
            headers.insert(header_name, header_value);
        }
        builder = builder.default_headers(headers);
    }

    Ok(builder.build()?)
}

/// Parses `value` into an HTTP [`HeaderValue`], mapping errors to [`ClientError::InvalidHeader`].
pub(crate) fn header_value(name: &str, value: &str) -> Result<HeaderValue, ClientError> {
    HeaderValue::from_str(value).map_err(|err| ClientError::InvalidHeader {
        name: name.to_owned(),
        message: err.to_string(),
    })
}

/// Default maximum number of retry attempts for transient failures.
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Default base backoff delay in milliseconds between retry attempts.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 250;

/// Maximum byte length of a single SSE line before failing with [`ClientError::StreamParse`].
pub(crate) const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Default TCP / TLS connection timeout applied by [`build_http_client`].
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum backoff delay capped to avoid excessively long sleeps.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Returns `true` if `config.extra_headers` already defines `name` (case-insensitive).
pub(crate) fn has_extra_header(config: &ProviderConfig, name: &str) -> bool {
    config
        .extra_headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case(name))
}

/// Resolves an API credential from `config`, or falls back to the non-empty `env_var` env var.
pub(crate) async fn resolve_credential(
    config: &ProviderConfig,
    env_var: &str,
) -> Result<Option<String>, ClientError> {
    if let Some(key) = config.resolve_api_key().await? {
        return Ok(Some(key));
    }

    if let Ok(env_key) = std::env::var(env_var) {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_owned()));
        }
    }

    Ok(None)
}

/// Stateful parser that translates SSE `data:` payloads into [`ResponseEvent`] items.
pub(crate) trait SseParser: Send + 'static {
    /// Parses a single trimmed, non-empty, non-`[DONE]` SSE `data:` payload.
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    );

    /// Called once after the underlying byte stream reaches EOF and any trailing line is flushed.
    fn on_eof(&mut self, _pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {}
}

/// Normalizes a MIME media type to its lowercase `type/subtype` essence.
///
/// Strips optional `;...` parameters, trims whitespace, lowercases ASCII, and returns `None` if
/// either the type or subtype is empty or contains extra `/` separators.
pub(crate) fn normalize_media_type(raw: &str) -> Option<String> {
    let essence = crate::attachments::strip_mime_params(raw);
    let (kind, subtype) = essence.split_once('/')?;
    let kind = kind.trim();
    let subtype = subtype.trim();
    if kind.is_empty() || subtype.is_empty() || subtype.contains('/') {
        return None;
    }
    Some(format!(
        "{}/{}",
        kind.to_ascii_lowercase(),
        subtype.to_ascii_lowercase()
    ))
}

/// Wraps a `reqwest` response byte stream in an SSE framer driven by `parser`.
pub(crate) fn sse_event_stream<P: SseParser>(
    response: reqwest::Response,
    parser: P,
) -> EventStream {
    sse_event_stream_from_bytes(response.bytes_stream(), parser)
}

/// Wraps an arbitrary byte stream in an SSE framer driven by `parser`.
pub(crate) fn sse_event_stream_from_bytes<S, B, E, P>(byte_stream: S, parser: P) -> EventStream
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
    P: SseParser,
{
    let guarded = stream::unfold(
        (Box::pin(byte_stream), 0usize, false),
        |(mut stream, mut line_len, done)| async move {
            if done {
                return None;
            }
            match stream.next().await {
                Some(Ok(chunk)) => {
                    if let Err(err) = check_sse_line_limit(chunk.as_ref(), &mut line_len) {
                        return Some((Err(err), (stream, line_len, true)));
                    }
                    Some((Ok(chunk), (stream, line_len, false)))
                }
                Some(Err(err)) => Some((Err(err.into()), (stream, line_len, true))),
                None => None,
            }
        },
    );

    let sse_stream = Box::pin(guarded.eventsource());
    let state = (sse_stream, parser, VecDeque::new(), false);

    let event_stream = stream::unfold(
        state,
        |(mut sse_stream, mut parser, mut pending, mut finished)| async move {
            loop {
                if let Some(item) = pending.pop_front() {
                    return Some((item, (sse_stream, parser, pending, finished)));
                }
                if finished {
                    return None;
                }

                match sse_stream.next().await {
                    Some(Ok(event)) => {
                        let payload = event.data.trim();
                        if !payload.is_empty() && payload != "[DONE]" {
                            parser.on_data(payload, &mut pending);
                        }
                    }
                    Some(Err(err)) => {
                        finished = true;
                        return Some((
                            Err(map_sse_error(err)),
                            (sse_stream, parser, pending, finished),
                        ));
                    }
                    None => {
                        finished = true;
                        parser.on_eof(&mut pending);
                    }
                }
            }
        },
    );

    Box::pin(event_stream)
}

fn check_sse_line_limit(bytes: &[u8], line_len: &mut usize) -> Result<(), ClientError> {
    for &b in bytes {
        if b == b'\n' || b == b'\r' {
            *line_len = 0;
        } else {
            *line_len += 1;
            if *line_len > MAX_SSE_LINE_BYTES {
                return Err(ClientError::StreamParse(format!(
                    "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
                )));
            }
        }
    }
    Ok(())
}

fn map_sse_error(err: EventStreamError<ClientError>) -> ClientError {
    match err {
        EventStreamError::Transport(client_err) => client_err,
        EventStreamError::Utf8(utf8_err) => {
            ClientError::StreamParse(format!("invalid UTF-8 in SSE stream: {utf8_err}"))
        }
        EventStreamError::Parser(parse_err) => {
            ClientError::StreamParse(format!("SSE parse error: {parse_err}"))
        }
    }
}

#[cfg(test)]
pub(crate) async fn collect_sse_chunks<P: SseParser>(
    chunks: Vec<Vec<u8>>,
    parser: P,
) -> Vec<Result<ResponseEvent, ClientError>> {
    let byte_stream = stream::iter(chunks.into_iter().map(Ok::<_, ClientError>));
    sse_event_stream_from_bytes(byte_stream, parser)
        .collect()
        .await
}

/// Returns `true` if `status` is a transient HTTP error that should be retried.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

/// Returns `true` if `err` is a transient transport error (connection or timeout).
fn is_retryable_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect()
}

/// Parses a numeric `Retry-After` header value in seconds, if present.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs: u64 = value.parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// Computes the delay before retry `attempt` (0-indexed) using exponential backoff, preferring
/// `retry_after` when provided and capping at [`MAX_RETRY_DELAY`].
fn retry_delay(base_delay_ms: u64, attempt: u32, retry_after: Option<Duration>) -> Duration {
    let delay = retry_after.unwrap_or_else(|| {
        let factor = 1u64.checked_shl(attempt).unwrap_or(u64::MAX);
        Duration::from_millis(base_delay_ms.saturating_mul(factor))
    });
    delay.min(MAX_RETRY_DELAY)
}

/// Sends an HTTP request built by `build_request`, retrying transient HTTP statuses (`429`, `500`,
/// `502`, `503`, `504`) and connection / timeout errors with exponential backoff.
pub(crate) async fn send_with_retry<F>(
    config: &ProviderConfig,
    mut build_request: F,
) -> Result<reqwest::Response, ClientError>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let max_retries = config.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let base_delay_ms = config
        .retry_base_delay_ms
        .unwrap_or(DEFAULT_RETRY_BASE_DELAY_MS);

    let mut attempt: u32 = 0;
    loop {
        match build_request().send().await {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return Ok(response);
                }

                if attempt < max_retries && is_retryable_status(status) {
                    let delay = retry_delay(
                        base_delay_ms,
                        attempt,
                        parse_retry_after(response.headers()),
                    );
                    drop(response);
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }

                let body = response.text().await.unwrap_or_default();
                return Err(ClientError::HttpStatus {
                    status: status.as_u16(),
                    body,
                });
            }

            Err(err) => {
                if attempt < max_retries && is_retryable_error(&err) {
                    let delay = retry_delay(base_delay_ms, attempt, None);
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                return Err(ClientError::Http(err));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use futures_util::{StreamExt as _, stream};
    use indoc::indoc;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request as WiremockRequest, Respond, ResponseTemplate};

    use super::{
        ClientError, MAX_RETRY_DELAY, MAX_SSE_LINE_BYTES, ReasoningEffort, ResponseEvent,
        SseParser, StopReason, build_http_client, normalize_media_type, parse_retry_after,
        resolve_credential, retry_delay, send_with_retry, sse_event_stream_from_bytes,
    };
    use crate::config::ProviderWire;
    use crate::test_support::test_provider_config;

    const TEST_CA_PEM: &str = indoc! {"
        -----BEGIN CERTIFICATE-----
        MIICETCCAbgCCQDJdUS14m8bWjAKBggqhkjOPQQDAjAXMRUwEwYDVQQDDAx0ZXN0
        LmludmFsaWQwHhcNMjYxMTMwMDk1MjAwWhcNMjYxMjAxMDk1MjAwWjAXMRUwEwYD
        VQQDDAx0ZXN0LmludmFsaWQwggFLMIIBAwYHKoZIzj0CATCB9wIBATAsBgcqhkjO
        PQEBAiEA/////wAAAAEAAAAAAAAAAAAAAAD///////////////8wWwQg/////wAA
        AAEAAAAAAAAAAAAAAAD///////////////wEIFrGNdiqOpPns+u9VXaYhrxlHQaw
        zFOw9jvOPD4n0mBLAxUAxJ02CIbnBJNqZnjhE50mt4GffpAEQQRrF9Hy4SxCR/i8
        5uVjpEDydwN9gS3rM6D0oTlF2JjClk/jQuL+Gn+bjufrSnwPnhYrzjNXazFezsu2
        QGg3v1H1AiEA/////wAAAAD//////////7zm+q2nF56E87nKwvxjJVECAQEDQgAE
        OvYM8OnZvwd3wGiHPbeXH1jGSl0BT/el4chhb37QqULW6cRcFXLu39F7Oi7nKatr
        po6nxG+RLOo2OTfMojPjvzAKBggqhkjOPQQDAgNHADBEAiAZv9lEi8cEU7HwyPKU
        dKd6+x5RFdCAUF0uIIyrVQxyxQIgKORyLumyytOzXJGaeF1A36OjB5pON7CIWxdm
        Gbktu40=
        -----END CERTIFICATE-----
    "};

    #[test]
    fn reasoning_effort_parses_and_formats() {
        let cases = [
            ("off", ReasoningEffort::Off),
            ("minimal", ReasoningEffort::Minimal),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("xhigh", ReasoningEffort::Xhigh),
            ("max", ReasoningEffort::Max),
        ];

        for (label, expected) in cases {
            assert_eq!(label.parse::<ReasoningEffort>().unwrap(), expected);
            assert_eq!(expected.to_string(), label);
        }

        assert_eq!(
            "none".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Off
        );
        assert_eq!(
            "  XHIGH \n".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Xhigh
        );
        assert!("invalid".parse::<ReasoningEffort>().is_err());
    }

    #[test]
    fn build_http_client_loads_extra_ca_certs() {
        let mut file = tempfile::NamedTempFile::new().expect("create temp pem");
        file.write_all(TEST_CA_PEM.as_bytes()).expect("write pem");

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.extra_ca_certs.push(file.path().to_path_buf());
        cfg.no_proxy = true;

        build_http_client(&cfg).expect("client should build with extra_ca_certs");
    }

    #[test]
    fn build_http_client_errors_on_missing_ca_cert() {
        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.extra_ca_certs
            .push(PathBuf::from("/nonexistent/path/to/ca.pem"));

        let err = build_http_client(&cfg).expect_err("missing cert must fail");
        assert!(matches!(err, ClientError::CaCert { .. }));
    }

    #[test]
    fn build_http_client_errors_on_invalid_ca_cert_pem() {
        let mut file = tempfile::NamedTempFile::new().expect("create temp pem");
        file.write_all(
            indoc! {"
                -----BEGIN CERTIFICATE-----
                !!!not-base64!!!
                -----END CERTIFICATE-----
            "}
            .as_bytes(),
        )
        .expect("write invalid pem");

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.extra_ca_certs.push(file.path().to_path_buf());

        let err = build_http_client(&cfg).expect_err("invalid pem must fail");
        assert!(matches!(err, ClientError::CaCert { .. }));
    }

    #[test]
    fn build_http_client_errors_on_invalid_extra_headers() {
        let mut bad_name = test_provider_config(ProviderWire::Google);
        bad_name
            .extra_headers
            .insert("Invalid Header Name".into(), "ok".into());
        let err = build_http_client(&bad_name).expect_err("invalid header name must fail");
        assert!(matches!(err, ClientError::InvalidHeader { .. }));

        let mut bad_value = test_provider_config(ProviderWire::Google);
        bad_value
            .extra_headers
            .insert("X-Test".into(), "line1\r\nline2".into());
        let err = build_http_client(&bad_value).expect_err("invalid header value must fail");
        assert!(matches!(err, ClientError::InvalidHeader { .. }));
    }

    struct SequenceResponder {
        responses: Vec<ResponseTemplate>,
        calls: Arc<AtomicUsize>,
    }

    impl Respond for SequenceResponder {
        fn respond(&self, _request: &WiremockRequest) -> ResponseTemplate {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.responses
                .get(idx)
                .or_else(|| self.responses.last())
                .cloned()
                .unwrap_or_else(|| ResponseTemplate::new(500))
        }
    }

    #[test]
    fn parse_retry_after_and_retry_delay_compute_backoff() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);

        headers.insert(RETRY_AFTER, HeaderValue::from_static(" 2 "));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(2)));

        headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-number"));
        assert_eq!(parse_retry_after(&headers), None);

        assert_eq!(retry_delay(100, 0, None), Duration::from_millis(100));
        assert_eq!(retry_delay(100, 1, None), Duration::from_millis(200));
        assert_eq!(retry_delay(100, 2, None), Duration::from_millis(400));
        assert_eq!(
            retry_delay(100, 0, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            retry_delay(100, 0, Some(Duration::from_secs(120))),
            MAX_RETRY_DELAY
        );
    }

    #[tokio::test]
    async fn send_with_retry_retries_transient_429_and_503_until_success() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses: vec![
                    ResponseTemplate::new(429).insert_header("retry-after", "0"),
                    ResponseTemplate::new(503),
                    ResponseTemplate::new(200).set_body_string("ok"),
                ],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.max_retries = Some(3);
        cfg.retry_base_delay_ms = Some(1);
        let http = build_http_client(&cfg).unwrap();

        let response = send_with_retry(&cfg, || http.post(server.uri()))
            .await
            .expect("transient 429 and 503 should succeed on retry");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn send_with_retry_does_not_retry_non_retryable_status() {
        for status in [400u16, 401] {
            let server = MockServer::start().await;
            let calls = Arc::new(AtomicUsize::new(0));
            Mock::given(method("POST"))
                .respond_with(SequenceResponder {
                    responses: vec![ResponseTemplate::new(status).set_body_string("bad")],
                    calls: Arc::clone(&calls),
                })
                .mount(&server)
                .await;

            let mut cfg = test_provider_config(ProviderWire::Google);
            cfg.max_retries = Some(3);
            cfg.retry_base_delay_ms = Some(1);
            let http = build_http_client(&cfg).unwrap();

            let err = send_with_retry(&cfg, || http.post(server.uri()))
                .await
                .expect_err("non-retryable status must fail immediately");
            assert!(matches!(
                err,
                ClientError::HttpStatus { status: code, .. } if code == status
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn send_with_retry_returns_error_when_retries_exhausted() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses: vec![ResponseTemplate::new(503).set_body_string("unavailable")],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.max_retries = Some(2);
        cfg.retry_base_delay_ms = Some(1);
        let http = build_http_client(&cfg).unwrap();

        let err = send_with_retry(&cfg, || http.post(server.uri()))
            .await
            .expect_err("exhausted retries must return error");
        assert!(matches!(
            err,
            ClientError::HttpStatus { status: 503, ref body } if body == "unavailable"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn send_with_retry_triggers_timeout_cleanly() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses: vec![ResponseTemplate::new(200).set_delay(Duration::from_millis(500))],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.timeout_ms = Some(100);
        cfg.max_retries = Some(1);
        cfg.retry_base_delay_ms = Some(1);
        let http = build_http_client(&cfg).unwrap();

        let err = send_with_retry(&cfg, || http.post(server.uri()))
            .await
            .expect_err("request exceeding timeout_ms must time out");
        assert!(matches!(err, ClientError::Http(ref e) if e.is_timeout()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    struct RecordingParser {
        payloads: Vec<String>,
        eof_called: bool,
    }

    impl SseParser for RecordingParser {
        fn on_data(
            &mut self,
            payload: &str,
            pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
        ) {
            self.payloads.push(payload.to_owned());
            pending.push_back(Ok(ResponseEvent::TextDelta(payload.to_owned())));
        }

        fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
            self.eof_called = true;
            pending.push_back(Ok(ResponseEvent::Done(StopReason::EndTurn)));
        }
    }

    #[tokio::test]
    async fn sse_event_stream_handles_crlf_empty_done_and_eof() {
        let raw = indoc! {"

            : comment
            data:

            data: [DONE]

            data: first

            data: second

        "}
        .replace('\n', "\r\n");
        let bytes = stream::iter([Ok::<_, ClientError>(raw.into_bytes())]);
        let mut events = sse_event_stream_from_bytes(
            bytes,
            RecordingParser {
                payloads: Vec::new(),
                eof_called: false,
            },
        );

        let mut collected = Vec::new();
        while let Some(item) = events.next().await {
            collected.push(item.expect("valid SSE event"));
        }

        assert_eq!(
            collected,
            vec![
                ResponseEvent::TextDelta("first".into()),
                ResponseEvent::TextDelta("second".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ]
        );
    }

    #[tokio::test]
    async fn sse_event_stream_handles_split_utf8_across_chunks() {
        let payload = indoc! {"
            data: 你好

        "};
        let bytes = payload.as_bytes();
        // Split right in the middle of the multi-byte UTF-8 character '你'.
        let split_at = payload.find('你').unwrap() + 1;
        let chunks = vec![bytes[..split_at].to_vec(), bytes[split_at..].to_vec()];

        let events: Vec<ResponseEvent> = super::collect_sse_chunks(
            chunks,
            RecordingParser {
                payloads: Vec::new(),
                eof_called: false,
            },
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

        assert_eq!(
            events,
            vec![
                ResponseEvent::TextDelta("你好".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ]
        );
    }

    #[tokio::test]
    async fn sse_event_stream_reports_invalid_utf8_and_line_overflow() {
        let invalid_utf8 = stream::iter([Ok::<_, ClientError>(vec![0xff, 0xfe, b'\n'])]);
        let mut utf8_stream = sse_event_stream_from_bytes(
            invalid_utf8,
            RecordingParser {
                payloads: Vec::new(),
                eof_called: false,
            },
        );
        assert!(matches!(
            utf8_stream.next().await,
            Some(Err(ClientError::StreamParse(msg))) if msg.contains("invalid UTF-8")
        ));

        // Complete line exceeding MAX_SSE_LINE_BYTES.
        let mut complete_buf = vec![b'a'; MAX_SSE_LINE_BYTES + 1];
        complete_buf.push(b'\n');
        let mut complete_stream = sse_event_stream_from_bytes(
            stream::iter([Ok::<_, ClientError>(complete_buf)]),
            RecordingParser {
                payloads: Vec::new(),
                eof_called: false,
            },
        );
        assert!(matches!(
            complete_stream.next().await,
            Some(Err(ClientError::StreamParse(msg))) if msg.contains("byte limit")
        ));
        assert!(complete_stream.next().await.is_none());

        // Unterminated buffer exceeding MAX_SSE_LINE_BYTES.
        let partial_buf = vec![b'b'; MAX_SSE_LINE_BYTES + 1];
        let mut partial_stream = sse_event_stream_from_bytes(
            stream::iter([Ok::<_, ClientError>(partial_buf)]),
            RecordingParser {
                payloads: Vec::new(),
                eof_called: false,
            },
        );
        assert!(matches!(
            partial_stream.next().await,
            Some(Err(ClientError::StreamParse(msg))) if msg.contains("byte limit")
        ));
        assert!(partial_stream.next().await.is_none());
    }

    #[tokio::test]
    async fn resolve_credential_uses_config_and_returns_none_when_unset() {
        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.api_key = Some("config-secret".into());
        let resolved = resolve_credential(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
            .await
            .unwrap();
        assert_eq!(resolved.as_deref(), Some("config-secret"));

        cfg.api_key = None;
        let missing = resolve_credential(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
            .await
            .unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn normalize_media_type_handles_case_parameters_and_invalid_inputs() {
        assert_eq!(
            normalize_media_type("Image/PNG").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            normalize_media_type(" application/pdf ; name=spec.pdf ").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(normalize_media_type("image/"), None);
        assert_eq!(normalize_media_type("audio/"), None);
        assert_eq!(normalize_media_type("video/"), None);
        assert_eq!(normalize_media_type("/png"), None);
        assert_eq!(normalize_media_type("image"), None);
        assert_eq!(normalize_media_type("image/png/extra"), None);
        assert_eq!(normalize_media_type(""), None);
    }
}
