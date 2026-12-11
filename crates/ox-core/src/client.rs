//! Streaming LLM wire trait, request / event types, and shared HTTP client builder.

pub mod anthropic;
pub mod google;
pub mod openai;

use std::collections::VecDeque;
use std::fmt;
use std::io::Cursor;
use std::ops::AddAssign;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Stream, StreamExt as _, stream};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sse_stream::SseByteStream;
use thiserror::Error;

use crate::config::{ConfigError, ProviderConfig, ProviderWire};
use crate::message::{AttachmentSource, Message, ToolSpec};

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
            "off" => Ok(Self::Off),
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

/// Default maximum number of retry attempts for transient failures.
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Default base backoff delay in milliseconds between retry attempts.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 250;

/// Maximum byte length of a single SSE line before failing with [`ClientError::StreamParse`].
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Default TCP / TLS connection timeout applied by [`build_http_client`].
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum backoff delay capped to avoid excessively long sleeps.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Builds a streaming [`Wire`] client for `config` according to its [`ProviderWire`] protocol.
pub fn build_wire(config: ProviderConfig) -> Result<Arc<dyn Wire>, ClientError> {
    let wire: Arc<dyn Wire> = match config.wire {
        ProviderWire::Anthropic => Arc::new(anthropic::AnthropicWire::new(config)?),
        ProviderWire::Google => Arc::new(google::GoogleWire::new(config)?),
        ProviderWire::OpenAi => Arc::new(openai::OpenAiWire::new(config)?),
    };
    Ok(wire)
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
        builder = builder.tls_certs_merge(extra_certs);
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

/// Resolves an optional authentication header unless `config.extra_headers` already defines any
/// header listed in `existing_headers`.
pub(crate) async fn resolve_auth_header(
    config: &ProviderConfig,
    existing_headers: &[&str],
    env_var: &str,
    header_name: &'static str,
    bearer: bool,
) -> Result<Option<(&'static str, HeaderValue)>, ClientError> {
    if existing_headers
        .iter()
        .any(|name| has_extra_header(config, name))
    {
        return Ok(None);
    }
    let Some(credential) = resolve_credential(config, env_var).await? else {
        return Ok(None);
    };
    let raw = if bearer {
        format!("Bearer {credential}")
    } else {
        credential
    };
    Ok(Some((header_name, header_value(header_name, &raw)?)))
}

/// POSTs `body` as JSON to `url` with `headers` and retry, returning an SSE event stream driven
/// by `parser`.
pub(crate) async fn post_sse<B, P>(
    http: &reqwest::Client,
    config: &ProviderConfig,
    url: &str,
    body: &B,
    headers: &[(&str, HeaderValue)],
    parser: P,
) -> Result<EventStream, ClientError>
where
    B: Serialize + Sync,
    P: SseParser,
{
    let response = send_with_retry(config, || {
        let mut request = http.post(url).json(body);
        for (name, value) in headers {
            request = request.header(*name, value.clone());
        }
        request
    })
    .await?;
    Ok(sse_event_stream(response, parser))
}

/// Stateful parser that translates SSE `data:` payloads into [`ResponseEvent`] items.
pub(crate) trait SseParser: Send + 'static {
    /// Provider name included in JSON parse error messages.
    const PROVIDER: &'static str;

    /// Wire-specific JSON payload deserialized from each SSE `data:` frame.
    type Event: DeserializeOwned;

    /// Parses a single trimmed, non-empty, non-`[DONE]` SSE `data:` payload.
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match serde_json::from_str::<Self::Event>(payload) {
            Ok(event) => self.on_event(event, pending),
            Err(err) => pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse {} SSE event: {err}",
                Self::PROVIDER
            )))),
        }
    }

    /// Processes one decoded SSE event and appends zero or more [`ResponseEvent`] items.
    fn on_event(
        &mut self,
        event: Self::Event,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    );

    /// Called once after the underlying byte stream reaches EOF and any trailing line is flushed.
    fn on_eof(&mut self, _pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {}
}

/// Extracts a base64 attachment's normalized MIME media type and payload for wire serialization.
pub(crate) fn extract_base64_attachment<'a>(
    wire_name: &str,
    media_type: &str,
    source: &'a AttachmentSource,
) -> Result<(String, &'a str), ClientError> {
    let AttachmentSource::Base64 { data } = source else {
        return Err(ClientError::UnsupportedContent(format!(
            "unresolved blob_ref attachment cannot be serialized on the {wire_name} wire"
        )));
    };
    let Some(normalized) = normalize_media_type(media_type) else {
        return Err(ClientError::UnsupportedContent(format!(
            "unsupported attachment media type `{media_type}` on the {wire_name} wire"
        )));
    };
    Ok((normalized, data.as_str()))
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
    let guarded = guard_sse_line_length(byte_stream);
    let sse_stream = Box::pin(SseByteStream::new(guarded));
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
                        if let Some(payload) = event.data.as_deref().map(str::trim)
                            && !payload.is_empty()
                            && payload != "[DONE]"
                        {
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

fn guard_sse_line_length<S, B, E>(
    byte_stream: S,
) -> impl Stream<Item = Result<Cursor<B>, ClientError>> + Send + 'static
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
{
    stream::unfold(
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
                    Some((Ok(Cursor::new(chunk)), (stream, line_len, false)))
                }
                Some(Err(err)) => Some((Err(err.into()), (stream, line_len, true))),
                None => None,
            }
        },
    )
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

fn map_sse_error(err: sse_stream::Error) -> ClientError {
    match err {
        sse_stream::Error::Body(body_err) => match body_err.downcast::<ClientError>() {
            Ok(client_err) => *client_err,
            Err(other) => ClientError::StreamParse(format!("SSE body error: {other}")),
        },
        sse_stream::Error::Utf8Parse(utf8_err) => {
            ClientError::StreamParse(format!("invalid UTF-8 in SSE stream: {utf8_err}"))
        }
        other => ClientError::StreamParse(format!("SSE parse error: {other}")),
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

#[cfg(test)]
mod tests;
