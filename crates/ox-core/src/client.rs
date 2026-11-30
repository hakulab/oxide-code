//! Streaming LLM wire trait, request / event types, and shared HTTP client builder.

pub mod google;

use std::path::PathBuf;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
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
    /// A complete tool call emitted by the model.
    ToolCall {
        /// Call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// Parsed JSON arguments.
        arguments: Value,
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
}

/// Boxed stream of [`ResponseEvent`] items.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<ResponseEvent, ClientError>> + Send>>;

/// Wire protocol abstraction for streaming LLM completions.
#[async_trait]
pub trait Wire: Send + Sync {
    /// Sends `req` and returns a stream of wire-neutral [`ResponseEvent`] items.
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError>;
}

/// Builds a [`reqwest::Client`] honoring `extra_ca_certs`, `no_proxy`, and `extra_headers`.
pub fn build_http_client(config: &ProviderConfig) -> Result<reqwest::Client, ClientError> {
    let mut builder = reqwest::Client::builder();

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
            let header_value =
                HeaderValue::from_str(value).map_err(|err| ClientError::InvalidHeader {
                    name: name.clone(),
                    message: err.to_string(),
                })?;
            headers.insert(header_name, header_value);
        }
        builder = builder.default_headers(headers);
    }

    Ok(builder.build()?)
}
