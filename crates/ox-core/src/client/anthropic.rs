//! Native Anthropic Messages streaming wire implementation.

use std::collections::VecDeque;

use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, has_extra_header,
    resolve_credential, send_with_retry, sse_event_stream, sse_event_stream_from_bytes,
};
use crate::config::ProviderConfig;
use crate::message::{ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the Anthropic Messages API.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Default `anthropic-version` header sent with every request.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Default `max_tokens` sent when [`Request::max_output_tokens`] is `None`.
pub const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Streaming client for the native Anthropic Messages API.
#[derive(Debug, Clone)]
pub struct AnthropicWire {
    http: reqwest::Client,
    config: ProviderConfig,
}

impl AnthropicWire {
    /// Creates a new [`AnthropicWire`] from a [`ProviderConfig`].
    pub fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        let http = build_http_client(&config)?;
        Ok(Self { http, config })
    }

    fn endpoint(&self) -> String {
        let base = self
            .config
            .base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }
}

#[async_trait]
impl Wire for AnthropicWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint();
        let body = AnthropicRequest::from_request(&req)?;

        let add_version = !has_extra_header(&self.config, "anthropic-version");
        let has_auth_header = has_extra_header(&self.config, "authorization")
            || has_extra_header(&self.config, "x-api-key");

        let auth_header = if !has_auth_header
            && let Some(credential) = resolve_credential(&self.config, "ANTHROPIC_API_KEY").await?
        {
            Some(super::header_value("x-api-key", &credential)?)
        } else {
            None
        };

        let response = send_with_retry(&self.config, || {
            let mut request = self.http.post(&url).json(&body);
            if add_version {
                request = request.header("anthropic-version", DEFAULT_ANTHROPIC_VERSION);
            }
            if let Some(value) = &auth_header {
                request = request.header("x-api-key", value.clone());
            }
            request
        })
        .await?;

        Ok(sse_event_stream(response, AnthropicSseParser::default()))
    }
}

/// Parses a byte chunk stream of Anthropic Messages SSE frames into [`ResponseEvent`] items.
pub fn parse_sse_stream<S, B, E>(byte_stream: S) -> EventStream
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
{
    sse_event_stream_from_bytes(byte_stream, AnthropicSseParser::default())
}

enum ActiveBlock {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        initial_input: Option<Value>,
        input_buf: String,
    },
    Other,
}

#[derive(Default)]
struct AnthropicSseParser {
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    stop_reason: Option<StopReason>,
    active_block: Option<ActiveBlock>,
}

impl SseParser for AnthropicSseParser {
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match serde_json::from_str::<AnthropicSseEvent>(payload) {
            Ok(event) => self.emit_event(event, pending),
            Err(err) => pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse Anthropic SSE event: {err}"
            )))),
        }
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        if let Some(ActiveBlock::ToolUse { name, .. }) = self.active_block.take() {
            pending.push_back(Err(ClientError::StreamParse(format!(
                "stream ended with unclosed tool_use block `{name}`"
            ))));
        }
    }
}

impl AnthropicSseParser {
    fn emit_event(
        &mut self,
        event: AnthropicSseEvent,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match event {
            AnthropicSseEvent::MessageStart { message } => self.handle_message_start(message),
            AnthropicSseEvent::ContentBlockStart { content_block } => {
                self.handle_content_block_start(content_block, pending);
            }
            AnthropicSseEvent::ContentBlockDelta { delta } => {
                self.handle_content_block_delta(delta, pending);
            }
            AnthropicSseEvent::ContentBlockStop => self.handle_content_block_stop(pending),
            AnthropicSseEvent::MessageDelta { delta, usage } => {
                self.handle_message_delta(delta, usage, pending);
            }
            AnthropicSseEvent::MessageStop => self.handle_message_stop(pending),
            AnthropicSseEvent::Error { error } => Self::handle_error(&error, pending),
            AnthropicSseEvent::Ping | AnthropicSseEvent::Other => {}
        }
    }

    fn handle_message_start(&mut self, message: Option<AnthropicMessageStart>) {
        if let Some(usage) = message.and_then(|m| m.usage) {
            self.input_tokens = usage.input.unwrap_or(0);
            self.cache_read_tokens = usage.cache_read.unwrap_or(0);
            self.cache_write_tokens = usage.cache_creation.unwrap_or(0);
        }
    }

    fn handle_content_block_start(
        &mut self,
        content_block: AnthropicStartBlock,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match content_block {
            AnthropicStartBlock::Text { text } => {
                self.active_block = Some(ActiveBlock::Text);
                if let Some(text) = text
                    && !text.is_empty()
                {
                    pending.push_back(Ok(ResponseEvent::TextDelta(text)));
                }
            }

            AnthropicStartBlock::Thinking {
                thinking,
                signature,
            } => {
                self.active_block = Some(ActiveBlock::Thinking);
                let text = thinking.unwrap_or_default();
                if !text.is_empty() || signature.is_some() {
                    pending.push_back(Ok(ResponseEvent::ReasoningDelta { text, signature }));
                }
            }

            AnthropicStartBlock::RedactedThinking { data } => {
                self.active_block = Some(ActiveBlock::Other);
                if !data.is_empty() {
                    pending.push_back(Ok(ResponseEvent::RedactedReasoning(data)));
                }
            }

            AnthropicStartBlock::ToolUse { id, name, input } => {
                self.active_block = Some(ActiveBlock::ToolUse {
                    id,
                    name,
                    initial_input: input,
                    input_buf: String::new(),
                });
            }

            AnthropicStartBlock::Other => {
                self.active_block = Some(ActiveBlock::Other);
            }
        }
    }

    fn handle_content_block_delta(
        &mut self,
        delta: AnthropicDelta,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match delta {
            AnthropicDelta::TextDelta { text } => {
                if !text.is_empty() {
                    pending.push_back(Ok(ResponseEvent::TextDelta(text)));
                }
            }

            AnthropicDelta::ThinkingDelta { thinking } => {
                if !thinking.is_empty() {
                    pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                        text: thinking,
                        signature: None,
                    }));
                }
            }

            AnthropicDelta::SignatureDelta { signature } => {
                pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                    text: String::new(),
                    signature: Some(signature),
                }));
            }

            AnthropicDelta::InputJsonDelta { partial_json } => {
                if let Some(ActiveBlock::ToolUse { input_buf, .. }) = &mut self.active_block {
                    input_buf.push_str(&partial_json);
                }
            }

            AnthropicDelta::Other => {}
        }
    }

    fn handle_content_block_stop(
        &mut self,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(ActiveBlock::ToolUse {
            id,
            name,
            initial_input,
            input_buf,
        }) = self.active_block.take()
        {
            let trimmed = input_buf.trim();
            let arguments = if trimmed.is_empty() {
                Ok(initial_input.unwrap_or_else(|| Value::Object(Map::new())))
            } else {
                serde_json::from_str::<Value>(trimmed).map_err(|err| {
                    ClientError::StreamParse(format!(
                        "failed to parse tool_use input JSON for `{name}`: {err}"
                    ))
                })
            };
            match arguments {
                Ok(arguments) => {
                    pending.push_back(Ok(ResponseEvent::ToolCall {
                        id,
                        name,
                        arguments,
                        thought_signature: None,
                    }));
                }
                Err(err) => pending.push_back(Err(err)),
            }
        }
    }

    fn handle_message_delta(
        &mut self,
        delta: Option<AnthropicMessageDelta>,
        usage: Option<AnthropicUsage>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(reason) = delta.and_then(|d| d.stop_reason) {
            self.stop_reason = Some(match reason.as_str() {
                "end_turn" => StopReason::EndTurn,
                "tool_use" => StopReason::ToolUse,
                "max_tokens" => StopReason::MaxTokens,
                "stop_sequence" => StopReason::StopSequence,
                other => StopReason::Other(other.to_owned()),
            });
        }
        if let Some(usage) = usage {
            pending.push_back(Ok(ResponseEvent::Usage(Usage {
                input_tokens: usage.input.unwrap_or(self.input_tokens),
                output_tokens: usage.output.unwrap_or(0),
                reasoning_tokens: usage
                    .output_tokens_details
                    .and_then(|d| d.thinking_tokens)
                    .unwrap_or(0),
                cache_read_tokens: usage.cache_read.unwrap_or(self.cache_read_tokens),
                cache_write_tokens: usage.cache_creation.unwrap_or(self.cache_write_tokens),
            })));
        }
    }

    fn handle_message_stop(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        let reason = self.stop_reason.take().unwrap_or(StopReason::EndTurn);
        pending.push_back(Ok(ResponseEvent::Done(reason)));
    }

    fn handle_error(
        error: &AnthropicStreamError,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let kind = error.error_type.as_deref().unwrap_or("unknown_error");
        let message = error.message.as_deref().unwrap_or("no error message");
        pending.push_back(Err(ClientError::StreamParse(format!(
            "Anthropic stream error ({kind}): {message}"
        ))));
    }
}

#[derive(Debug, Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    messages: Vec<AnthropicMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig>,
    cache_control: AnthropicCacheControl,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct AnthropicThinking {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    display: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct AnthropicOutputConfig {
    effort: &'static str,
}

#[derive(Debug, Serialize)]
struct AnthropicCacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl<'a> AnthropicRequest<'a> {
    fn from_request(req: &'a Request) -> Result<Self, ClientError> {
        let thinking = req.reasoning_effort.map(|effort| match effort {
            ReasoningEffort::Off => AnthropicThinking {
                kind: "disabled",
                display: None,
            },
            _ => AnthropicThinking {
                kind: "adaptive",
                display: Some("summarized"),
            },
        });
        let output_config = req.reasoning_effort.and_then(|effort| {
            let effort = match effort {
                ReasoningEffort::Off => return None,
                ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Xhigh => "xhigh",
                ReasoningEffort::Max => "max",
            };
            Some(AnthropicOutputConfig { effort })
        });

        let messages = req
            .messages
            .iter()
            .map(AnthropicMessage::from_message)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            model: req.model.as_str(),
            max_tokens: req.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            system: req.system.as_deref(),
            messages,
            tools: req.tools.iter().map(AnthropicTool::from_spec).collect(),
            thinking,
            output_config,
            cache_control: AnthropicCacheControl { kind: "ephemeral" },
            stream: true,
        })
    }
}

#[derive(Debug, Serialize)]
struct AnthropicMessage<'a> {
    role: &'static str,
    content: Vec<AnthropicContentBlock<'a>>,
}

impl<'a> AnthropicMessage<'a> {
    fn from_message(msg: &'a Message) -> Result<Self, ClientError> {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let content = msg
            .content
            .iter()
            .map(AnthropicContentBlock::from_block)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { role, content })
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlock<'a> {
    Text {
        text: &'a str,
    },
    Image {
        source: AnthropicBase64Source<'a>,
    },
    Document {
        source: AnthropicBase64Source<'a>,
    },
    Thinking {
        thinking: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<&'a str>,
    },
    RedactedThinking {
        data: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: &'a Value,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: &'a str,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

#[derive(Debug, Serialize)]
struct AnthropicBase64Source<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: &'a str,
}

impl<'a> AnthropicContentBlock<'a> {
    fn from_block(block: &'a ContentBlock) -> Result<Self, ClientError> {
        match block {
            ContentBlock::Text { text } => Ok(Self::Text {
                text: text.as_str(),
            }),

            ContentBlock::Attachment {
                media_type, source, ..
            } => {
                let (normalized, data) =
                    extract_base64_attachment("Anthropic", media_type, source)?;
                if normalized.starts_with("image/") {
                    Ok(Self::Image {
                        source: AnthropicBase64Source {
                            kind: "base64",
                            media_type: normalized,
                            data,
                        },
                    })
                } else if normalized == "application/pdf" {
                    Ok(Self::Document {
                        source: AnthropicBase64Source {
                            kind: "base64",
                            media_type: normalized,
                            data,
                        },
                    })
                } else {
                    Err(ClientError::UnsupportedContent(format!(
                        "unsupported attachment media type `{media_type}` on the Anthropic wire"
                    )))
                }
            }

            ContentBlock::Reasoning { text, signature } => Ok(Self::Thinking {
                thinking: text.as_str(),
                signature: signature.as_deref(),
            }),

            ContentBlock::RedactedReasoning { data } => Ok(Self::RedactedThinking {
                data: data.as_str(),
            }),

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature: _,
            } => Ok(Self::ToolUse {
                id: id.as_str(),
                name: name.as_str(),
                input: arguments,
            }),

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => Ok(Self::ToolResult {
                tool_use_id: call_id.as_str(),
                content: content.as_str(),
                is_error: *is_error,
            }),
        }
    }
}

#[derive(Debug, Serialize)]
struct AnthropicTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a Value,
}

impl<'a> AnthropicTool<'a> {
    fn from_spec(spec: &'a ToolSpec) -> Self {
        Self {
            name: spec.name.as_str(),
            description: spec.description.as_str(),
            input_schema: &spec.input_schema,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicSseEvent {
    MessageStart {
        message: Option<AnthropicMessageStart>,
    },
    ContentBlockStart {
        content_block: AnthropicStartBlock,
    },
    ContentBlockDelta {
        delta: AnthropicDelta,
    },
    ContentBlockStop,
    MessageDelta {
        delta: Option<AnthropicMessageDelta>,
        usage: Option<AnthropicUsage>,
    },
    MessageStop,
    Error {
        error: AnthropicStreamError,
    },
    Ping,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageStart {
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    #[serde(rename = "input_tokens")]
    input: Option<u64>,
    #[serde(rename = "output_tokens")]
    output: Option<u64>,
    #[serde(rename = "cache_read_input_tokens")]
    cache_read: Option<u64>,
    #[serde(rename = "cache_creation_input_tokens")]
    cache_creation: Option<u64>,
    output_tokens_details: Option<AnthropicOutputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct AnthropicOutputTokensDetails {
    thinking_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicStartBlock {
    Text {
        text: Option<String>,
    },
    Thinking {
        thinking: Option<String>,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Option<Value>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageDelta {
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicStreamError {
    #[serde(rename = "type")]
    error_type: Option<String>,
    message: Option<String>,
}

#[cfg(test)]
mod tests;
