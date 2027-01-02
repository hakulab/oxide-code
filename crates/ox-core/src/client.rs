//! Streaming LLM wire trait, request / event types, and shared HTTP client builder.

pub mod anthropic;
mod auth;
pub mod google;
pub mod openai;

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::io::Cursor;
use std::marker::PhantomData;
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Stream, StreamExt as _, stream};
use ox_protocol::plugin::ProviderWireHints;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sse_stream::SseByteStream;
use thiserror::Error;

use self::auth::{CredentialCache, ResolvedRequestAuth};
use crate::config::{ConfigError, ProviderConfig, ProviderWire, deep_merge_json_value};
use crate::message::{AttachmentSource, Message, ToolSpec};
use crate::retry::BackoffPolicy;

pub use ox_protocol::plugin::ReasoningEffort;

pub use self::auth::{
    AuthPluginRegistry, ResolvedAuthProvider, format_auth_account, format_auth_login_summary,
    resolve_auth_provider,
};

/// Formats a user-facing message when `model` does not support configurable reasoning effort.
#[must_use]
pub fn format_reasoning_effort_unsupported(model: &str) -> String {
    format!("Model `{model}` does not support reasoning effort")
}

/// Errors produced while building a client or streaming a response.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Configuration or credential resolution failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Provider authentication failed or requires interactive sign-in.
    #[error("authentication error: {0}")]
    Auth(String),
    /// Underlying HTTP transport error.
    #[error("{}", format_provider_http_error(.provider.as_deref(), .source))]
    Http {
        /// Configured provider alias, when known.
        provider: Option<String>,
        /// Underlying reqwest transport error.
        #[source]
        source: reqwest::Error,
    },
    /// Server returned a non-success HTTP status.
    #[error("provider returned HTTP {status}: {}", format_http_status_body(.body))]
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
    /// Request contained an invalid model identifier for the provider endpoint.
    #[error("invalid model identifier `{0}`")]
    InvalidModel(String),
    /// `extra_body` attempted to override a protected core wire key.
    #[error("extra_body cannot override protected wire key `{0}`")]
    InvalidExtraBodyKey(String),
}

impl From<reqwest::Error> for ClientError {
    fn from(source: reqwest::Error) -> Self {
        Self::Http {
            provider: None,
            source,
        }
    }
}

impl ClientError {
    pub(crate) fn with_provider(mut self, provider: Option<&str>) -> Self {
        if let Self::Http {
            provider: slot @ None,
            ..
        } = &mut self
        {
            *slot = provider.map(str::to_owned);
        }
        self
    }
}

fn format_provider_http_error(provider: Option<&str>, err: &dyn std::error::Error) -> String {
    let detail = format_http_error(err);
    match provider {
        Some(alias) => format!("HTTP error (provider `{alias}`): {detail}"),
        None => format!("HTTP error: {detail}"),
    }
}

fn format_http_error(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let detail = cause.to_string();
        if !detail.is_empty() && !out.contains(&detail) {
            out.push_str(": ");
            out.push_str(&detail);
        }
        source = cause.source();
    }
    out
}

fn format_http_status_body(body: &str) -> Cow<'_, str> {
    let trimmed = body.trim();
    if let Some(message) = extract_json_error_message(trimmed) {
        return Cow::Owned(message);
    }
    Cow::Borrowed(body)
}

pub(crate) fn extract_json_error_message(raw: &str) -> Option<String> {
    let value = serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    let target = value
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(&value);
    let message = target
        .get("error")
        .and_then(|inner| inner.get("message"))
        .or_else(|| target.get("message"))
        .and_then(Value::as_str)?
        .trim();
    (!message.is_empty()).then(|| message.to_owned())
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
    /// Server paused a long-running server-tool turn and expects continuation.
    PauseTurn,
    /// Matched a stop sequence.
    StopSequence,
    /// Provider-specific or unrecognized finish reason.
    Other(String),
}

impl StopReason {
    /// Returns the wire-normalized identifier for this stop reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::ToolUse => "tool_use",
            Self::PauseTurn => "pause_turn",
            Self::StopSequence => "stop_sequence",
            Self::Other(other) => other.as_str(),
        }
    }
}

/// Token accounting reported by a provider.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Input / prompt tokens consumed.
    pub input_tokens: u64,
    /// Output / candidate tokens generated.
    pub output_tokens: u64,
    /// Prompt tokens served from provider cache, if reported.
    pub cache_read_tokens: u64,
    /// Prompt tokens written into provider cache, if reported.
    pub cache_write_tokens: u64,
    /// Reasoning / thought tokens generated, if reported separately.
    pub reasoning_tokens: u64,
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
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(rhs.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(rhs.cache_write_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(rhs.reasoning_tokens);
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
        /// Provider wire that emitted this block.
        wire: Option<ProviderWire>,
    },
    /// Opaque or redacted reasoning payload to preserve verbatim for multi-turn replay.
    RedactedReasoning {
        /// Provider-specific opaque payload.
        data: String,
        /// Provider wire that emitted this block.
        wire: Option<ProviderWire>,
    },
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
        /// Provider wire that emitted `thought_signature`.
        wire: Option<ProviderWire>,
    },
    /// Citation or grounding metadata attached to the current assistant text block.
    Citation(Value),
    /// A provider-native server-side tool invocation emitted by the model.
    ServerToolUse {
        /// Unique identifier for correlating the matching [`ResponseEvent::ServerToolResult`].
        id: String,
        /// Name of the provider-native server tool.
        name: String,
        /// Parsed JSON input arguments.
        input: Value,
        /// Provider wire that emitted this block.
        wire: Option<ProviderWire>,
        /// Additional provider-specific wire fields preserved verbatim for multi-turn replay.
        extra: Map<String, Value>,
    },
    /// The provider-supplied result of a [`ResponseEvent::ServerToolUse`].
    ServerToolResult {
        /// Identifier of the originating [`ResponseEvent::ServerToolUse`].
        tool_use_id: String,
        /// Provider-native JSON result payload.
        content: Value,
        /// Whether the server tool invocation reported an error.
        is_error: bool,
        /// Provider wire that emitted this block.
        wire: Option<ProviderWire>,
        /// Additional provider-specific wire fields preserved verbatim for multi-turn replay.
        extra: Map<String, Value>,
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
    /// Provider-native server-side tool JSON objects appended verbatim to the wire `tools` array.
    pub server_tools: Vec<Value>,
    /// Additional top-level JSON fields merged into the outbound wire request body.
    pub extra_body: BTreeMap<String, Value>,
    /// Optional maximum output tokens.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional stable per-session prompt cache routing key.
    pub prompt_cache_key: Option<String>,
}

/// Core wire payload keys that `extra_body` is not allowed to override.
pub const PROTECTED_WIRE_KEYS: &[&str] = &[
    "model",
    "messages",
    "input",
    "contents",
    "stream",
    "system",
    "systemInstruction",
    "instructions",
    "tools",
];

/// Outbound JSON body wrapper that avoids DOM allocation when `extra_body` is empty.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum OutboundBody<T> {
    Direct(T),
    Merged(Value),
}

/// Serializes `wire_req` directly when `extra_body` is empty, or merges `extra_body` into a JSON
/// object after rejecting any protected core wire keys.
pub(crate) fn serialize_with_extra_body<T: Serialize>(
    wire_req: T,
    extra_body: &BTreeMap<String, Value>,
) -> Result<OutboundBody<T>, ClientError> {
    if extra_body.is_empty() {
        return Ok(OutboundBody::Direct(wire_req));
    }
    for key in extra_body.keys() {
        if PROTECTED_WIRE_KEYS.contains(&key.as_str()) {
            return Err(ClientError::InvalidExtraBodyKey(key.clone()));
        }
    }
    let mut value =
        serde_json::to_value(&wire_req).map_err(|err| ClientError::StreamParse(err.to_string()))?;
    if let Some(obj) = value.as_object_mut() {
        for (key, extra_val) in extra_body {
            match obj.get_mut(key) {
                Some(existing) => deep_merge_json_value(existing, extra_val),
                None => {
                    obj.insert(key.clone(), extra_val.clone());
                }
            }
        }
    }
    Ok(OutboundBody::Merged(value))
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
pub const DEFAULT_MAX_RETRIES: u32 = 8;

/// Default base backoff delay in milliseconds between retry attempts.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 1_000;

/// Maximum byte length of a single SSE line before failing with [`ClientError::StreamParse`].
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum aggregate byte length of a single SSE event across lines before failing with
/// [`ClientError::StreamParse`].
const MAX_SSE_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of bytes retained from an HTTP error response body before UTF-8 decoding.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Default TCP / TLS connection timeout applied by [`build_http_client`].
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default per-chunk stream idle read timeout applied by [`build_http_client`].
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum backoff delay for computed exponential retries.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Maximum delay honored from a server `Retry-After` header.
const MAX_RETRY_AFTER_DELAY: Duration = Duration::from_secs(120);

/// Returns `true` when `origin` is absent (backward-compatible legacy block) or matches
/// `expected`.
pub(crate) fn wire_matches(origin: Option<ProviderWire>, expected: ProviderWire) -> bool {
    origin.is_none() || origin == Some(expected)
}

/// Wire-specific request encoder and SSE parser plugged into [`HttpWire`].
pub(crate) trait WireCodec: Send + Sync + 'static {
    /// Default API base URL used when neither provider config nor dynamic auth specifies one.
    const DEFAULT_BASE_URL: &'static str;

    /// Provider-native request payload serialized as JSON.
    type WireRequest<'a>: Serialize + Send + Sync;

    /// Stateful SSE event parser for this wire.
    type Parser: SseParser;

    /// Resolves the full streaming endpoint URL from a trimmed `base_url` and `req`.
    fn endpoint(base_url: &str, req: &Request) -> Result<String, ClientError>;

    /// Converts a wire-neutral [`Request`] into the provider-native request payload.
    fn build_wire_request(
        req: &Request,
        hints: ProviderWireHints,
    ) -> Result<Self::WireRequest<'_>, ClientError>;

    /// Creates a fresh SSE parser for a new stream.
    fn parser() -> Self::Parser;
}

/// Shared HTTP + credential + retry transport for all native streaming [`Wire`] implementations.
#[derive(Debug)]
pub(crate) struct HttpWire<C> {
    http: reqwest::Client,
    config: ProviderConfig,
    credentials: CredentialCache,
    _codec: PhantomData<fn() -> C>,
}

impl<C> Clone for HttpWire<C> {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            config: self.config.clone(),
            credentials: self.credentials.clone(),
            _codec: PhantomData,
        }
    }
}

impl<C: WireCodec> HttpWire<C> {
    #[cfg(test)]
    pub(crate) fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        Self::with_auth(None, config, None)
    }

    pub(crate) fn with_auth(
        provider_name: Option<String>,
        config: ProviderConfig,
        auth_registry: Option<AuthPluginRegistry>,
    ) -> Result<Self, ClientError> {
        let http = build_http_client(&config)
            .map_err(|err| err.with_provider(provider_name.as_deref()))?;
        Ok(Self {
            http,
            config,
            credentials: CredentialCache::with_auth(provider_name, auth_registry),
            _codec: PhantomData,
        })
    }
}

#[async_trait]
impl<C: WireCodec> Wire for HttpWire<C> {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        post_sse(
            &self.http,
            &self.config,
            &self.credentials,
            |auth| {
                let base = self
                    .config
                    .base_url
                    .as_deref()
                    .or(auth.base_url.as_deref())
                    .unwrap_or(C::DEFAULT_BASE_URL)
                    .trim_end_matches('/');
                let url = C::endpoint(base, &req)?;
                let wire_req = C::build_wire_request(&req, auth.wire_hints)?;
                let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
                Ok((url, body))
            },
            C::parser(),
        )
        .await
    }
}

/// Builds a streaming [`Wire`] client for `config` with an optional provider name and
/// [`AuthPluginRegistry`] for plugin-backed provider authentication.
pub fn build_wire(
    provider_name: Option<String>,
    config: ProviderConfig,
    auth_registry: Option<AuthPluginRegistry>,
) -> Result<Arc<dyn Wire>, ClientError> {
    let wire: Arc<dyn Wire> = match config.wire {
        ProviderWire::Anthropic => Arc::new(anthropic::AnthropicWire::with_auth(
            provider_name,
            config,
            auth_registry,
        )?),
        ProviderWire::Google => Arc::new(google::GoogleWire::with_auth(
            provider_name,
            config,
            auth_registry,
        )?),
        ProviderWire::OpenAi => Arc::new(openai::OpenAiWire::with_auth(
            provider_name,
            config,
            auth_registry,
        )?),
    };
    Ok(wire)
}

/// Validates a PEM CA certificate bundle at `path`, returning the number of parsed certificates.
///
/// Fails with [`ClientError::CaCert`] if the file is unreadable, contains invalid PEM data, or
/// contains zero certificates.
pub fn validate_ca_cert_file(path: &Path) -> Result<usize, ClientError> {
    Ok(load_ca_cert_bundle(path)?.len())
}

fn load_ca_cert_bundle(path: &Path) -> Result<Vec<reqwest::Certificate>, ClientError> {
    let pem = std::fs::read(path).map_err(|err| ClientError::CaCert {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| ClientError::CaCert {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    if certs.is_empty() {
        return Err(ClientError::CaCert {
            path: path.to_path_buf(),
            message: "no PEM certificates found".to_owned(),
        });
    }
    Ok(certs)
}

/// Builds a [`reqwest::Client`] honoring `timeout_ms`, `extra_ca_certs`, `no_proxy`, `proxy_url`,
/// and `proxy_url_file`, validating `extra_headers` eagerly, and restricting redirects to
/// same-origin 307 / 308 responses.
///
/// Request headers (including `extra_headers`) are merged per request in [`auth`] so
/// higher-priority credentials can suppress conflicting static auth headers.
pub(crate) fn build_http_client(config: &ProviderConfig) -> Result<reqwest::Client, ClientError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .read_timeout(DEFAULT_READ_TIMEOUT)
        .redirect(same_origin_redirect_policy());

    if let Some(timeout_ms) = config.timeout_ms {
        let timeout = Duration::from_millis(timeout_ms);
        builder = builder
            .timeout(timeout)
            .connect_timeout(timeout.min(DEFAULT_CONNECT_TIMEOUT))
            .read_timeout(timeout.min(DEFAULT_READ_TIMEOUT));
    }

    let proxy_url = config.resolve_proxy_url_parsed()?;
    if config.no_proxy {
        builder = builder.no_proxy();
    } else if let Some(url) = proxy_url {
        let proxy = reqwest::Proxy::all(url).map_err(|_| {
            ClientError::Config(ConfigError::ProxyConfig(
                "malformed proxy URL (expected a valid http:// or https:// URL)".to_owned(),
            ))
        })?;
        // Disable system / environment proxies so an explicit provider proxy takes sole effect.
        builder = builder.no_proxy().proxy(proxy);
    }

    let mut extra_certs = Vec::new();
    for cert_path in &config.extra_ca_certs {
        extra_certs.extend(load_ca_cert_bundle(cert_path)?);
    }
    if !extra_certs.is_empty() {
        // Use `tls_certs_only` so rustls / webpki verifies directly against these roots.
        // In reqwest 0.13, `tls_certs_merge` routes through rustls-platform-verifier / macOS
        // `SecTrustEvaluateWithError`, which rejects private-CA leaf certs >398 days (-67901).
        builder = builder.tls_certs_only(extra_certs);
    }

    for (name, value) in &config.extra_headers {
        _ = header_name(name)?;
        _ = header_value(name, value)?;
    }

    Ok(builder.build()?)
}

// Reqwest retains custom API-key headers across origins, and only 307 / 308 preserve the provider
// POST method and body.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.origin() == attempt.url().origin());
        if same_origin && matches!(attempt.status().as_u16(), 307 | 308) {
            reqwest::redirect::Policy::default().redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

/// Parses `name` into an HTTP [`HeaderName`], mapping errors to [`ClientError::InvalidHeader`].
pub(crate) fn header_name(name: &str) -> Result<HeaderName, ClientError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|err| ClientError::InvalidHeader {
        name: name.to_owned(),
        message: err.to_string(),
    })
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

/// POSTs a JSON request built from resolved auth metadata (URL and body) with retry, refreshing
/// dynamic credentials once on HTTP 401 and rebuilding the URL and body from the refreshed auth
/// state, and returns an SSE event stream driven by `parser`.
pub(crate) async fn post_sse<B, F, P>(
    http: &reqwest::Client,
    config: &ProviderConfig,
    credentials: &CredentialCache,
    mut build_request: F,
    parser: P,
) -> Result<EventStream, ClientError>
where
    B: Serialize + Sync,
    F: FnMut(&ResolvedRequestAuth) -> Result<(String, B), ClientError>,
    P: SseParser,
{
    let provider_name = credentials.provider_name();
    let auth = credentials.resolve(config).await?;
    let (url, body) = build_request(&auth)?;
    let response = match send_post_json(http, config, &url, &body, &auth.headers).await {
        Ok(response) => response,
        Err(ClientError::HttpStatus { status: 401, .. }) if auth.from_dynamic_auth => {
            let refreshed = credentials
                .refresh_after_unauthorized(config, auth.generation)
                .await?;
            let (refreshed_url, refreshed_body) = build_request(&refreshed)?;
            send_post_json(
                http,
                config,
                &refreshed_url,
                &refreshed_body,
                &refreshed.headers,
            )
            .await
            .map_err(|err| err.with_provider(provider_name))?
        }
        Err(err) => return Err(err.with_provider(provider_name)),
    };
    Ok(sse_event_stream(
        response,
        parser,
        provider_name.map(str::to_owned),
    ))
}

async fn send_post_json<B>(
    http: &reqwest::Client,
    config: &ProviderConfig,
    url: &str,
    body: &B,
    headers: &HeaderMap,
) -> Result<reqwest::Response, ClientError>
where
    B: Serialize + Sync,
{
    send_with_retry(config, || {
        http.post(url).json(body).headers(headers.clone())
    })
    .await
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
        event_name: Option<&str>,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match serde_json::from_str::<Self::Event>(payload) {
            Ok(event) => self.on_event(event_name, event, pending),
            Err(err) => {
                let provider = Self::PROVIDER;
                pending.push_back(Err(ClientError::StreamParse(format!(
                    "failed to parse {provider} SSE event: {err}"
                ))));
            }
        }
    }

    /// Processes one decoded SSE event and appends zero or more [`ResponseEvent`] items.
    fn on_event(
        &mut self,
        event_name: Option<&str>,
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
    let kind = kind.to_ascii_lowercase();
    let subtype = subtype.to_ascii_lowercase();
    Some(format!("{kind}/{subtype}"))
}

/// Wraps a `reqwest` response byte stream in an SSE framer driven by `parser`, attaching
/// `provider_name` to any mid-stream HTTP transport errors.
pub(crate) fn sse_event_stream<P: SseParser>(
    response: reqwest::Response,
    parser: P,
    provider_name: Option<String>,
) -> EventStream {
    let byte_stream = response.bytes_stream().map(move |chunk| {
        chunk.map_err(|err| ClientError::from(err).with_provider(provider_name.as_deref()))
    });
    sse_event_stream_from_bytes(byte_stream, parser)
}

/// Wraps an arbitrary byte stream in an SSE framer driven by `parser`.
pub(crate) fn sse_event_stream_from_bytes<S, B, E, P>(byte_stream: S, parser: P) -> EventStream
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
    P: SseParser,
{
    let guarded = guard_sse_limits(byte_stream);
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
                            let event_name = event
                                .event
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            parser.on_data(event_name, payload, &mut pending);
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

#[derive(Default)]
struct SseSizeGuard {
    line_len: usize,
    event_len: usize,
    last_was_cr: bool,
}

impl SseSizeGuard {
    fn check(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        for &b in bytes {
            if self.last_was_cr && b == b'\n' {
                self.last_was_cr = false;
                continue;
            }
            self.last_was_cr = b == b'\r';
            if matches!(b, b'\r' | b'\n') {
                if self.line_len == 0 {
                    self.event_len = 0;
                }
                self.line_len = 0;
                continue;
            }

            self.line_len += 1;
            if self.line_len > MAX_SSE_LINE_BYTES {
                return Err(ClientError::StreamParse(format!(
                    "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
                )));
            }
            self.event_len += 1;
            if self.event_len > MAX_SSE_EVENT_BYTES {
                return Err(ClientError::StreamParse(format!(
                    "SSE event exceeded {MAX_SSE_EVENT_BYTES} byte limit"
                )));
            }
        }
        Ok(())
    }
}

fn guard_sse_limits<S, B, E>(
    byte_stream: S,
) -> impl Stream<Item = Result<Cursor<B>, ClientError>> + Send + 'static
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
{
    stream::unfold(
        (Box::pin(byte_stream), SseSizeGuard::default(), false),
        |(mut stream, mut guard, done)| async move {
            if done {
                return None;
            }
            match stream.next().await {
                Some(Ok(chunk)) => {
                    if let Err(err) = guard.check(chunk.as_ref()) {
                        return Some((Err(err), (stream, guard, true)));
                    }
                    Some((Ok(Cursor::new(chunk)), (stream, guard, false)))
                }
                Some(Err(err)) => Some((Err(err.into()), (stream, guard, true))),
                None => None,
            }
        },
    )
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

/// Sends an HTTP request built by `build_request`, retrying transient HTTP statuses and
/// connection or timeout errors with exponential backoff.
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

                let body = read_bounded_error_body(response).await;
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
                return Err(ClientError::from(err));
            }
        }
    }
}

/// Returns `true` if `status` is a transient HTTP error that should be retried.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504 | 529)
}

async fn read_bounded_error_body(mut response: reqwest::Response) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                let remaining = MAX_ERROR_BODY_BYTES - buf.len();
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if chunk.len() > remaining {
                    truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(error = %err, "failed reading HTTP error response body");
                break;
            }
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str("\n[truncated]");
    }
    text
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

/// Computes the jittered delay before retry `attempt` (0-indexed).
fn retry_delay(base_delay_ms: u64, attempt: u32, retry_after: Option<Duration>) -> Duration {
    retry_backoff_policy(base_delay_ms).delay(attempt as usize, retry_after)
}

const fn retry_backoff_policy(base_delay_ms: u64) -> BackoffPolicy {
    BackoffPolicy::new(Duration::from_millis(base_delay_ms), MAX_RETRY_DELAY)
        .with_max_retry_after(MAX_RETRY_AFTER_DELAY)
        .with_jitter()
}

#[cfg(test)]
mod tests;
