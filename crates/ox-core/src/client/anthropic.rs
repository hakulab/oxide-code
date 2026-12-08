//! Native Anthropic Messages streaming wire implementation.

use std::collections::VecDeque;

use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, has_extra_header, normalize_media_type, resolve_credential,
    send_with_retry, sse_event_stream, sse_event_stream_from_bytes,
};
use crate::config::ProviderConfig;
use crate::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};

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
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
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

impl AnthropicRequest {
    fn from_request(req: &Request) -> Result<Self, ClientError> {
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
            model: req.model.clone(),
            max_tokens: req.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            system: req.system.clone(),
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
struct AnthropicMessage {
    role: &'static str,
    content: Vec<AnthropicContentBlock>,
}

impl AnthropicMessage {
    fn from_message(msg: &Message) -> Result<Self, ClientError> {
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
enum AnthropicContentBlock {
    Text {
        text: String,
    },
    Image {
        source: AnthropicBase64Source,
    },
    Document {
        source: AnthropicBase64Source,
    },
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

#[derive(Debug, Serialize)]
struct AnthropicBase64Source {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: String,
}

impl AnthropicContentBlock {
    fn from_block(block: &ContentBlock) -> Result<Self, ClientError> {
        match block {
            ContentBlock::Text { text } => Ok(Self::Text { text: text.clone() }),

            ContentBlock::Attachment {
                media_type, source, ..
            } => {
                let AttachmentSource::Base64 { data } = source else {
                    return Err(ClientError::UnsupportedContent(
                        "unresolved blob_ref attachment cannot be serialized on the Anthropic wire"
                            .into(),
                    ));
                };
                let Some(normalized) = normalize_media_type(media_type) else {
                    return Err(ClientError::UnsupportedContent(format!(
                        "unsupported attachment media type `{media_type}` on the Anthropic wire"
                    )));
                };
                if normalized.starts_with("image/") {
                    Ok(Self::Image {
                        source: AnthropicBase64Source {
                            kind: "base64",
                            media_type: normalized,
                            data: data.clone(),
                        },
                    })
                } else if normalized == "application/pdf" {
                    Ok(Self::Document {
                        source: AnthropicBase64Source {
                            kind: "base64",
                            media_type: normalized,
                            data: data.clone(),
                        },
                    })
                } else {
                    Err(ClientError::UnsupportedContent(format!(
                        "unsupported attachment media type `{media_type}` on the Anthropic wire"
                    )))
                }
            }

            ContentBlock::Reasoning { text, signature } => Ok(Self::Thinking {
                thinking: text.clone(),
                signature: signature.clone(),
            }),

            ContentBlock::RedactedReasoning { data } => {
                Ok(Self::RedactedThinking { data: data.clone() })
            }

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature: _,
            } => Ok(Self::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: arguments.clone(),
            }),

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => Ok(Self::ToolResult {
                tool_use_id: call_id.clone(),
                content: content.clone(),
                is_error: *is_error,
            }),
        }
    }
}

#[derive(Debug, Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: Value,
}

impl AnthropicTool {
    fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            input_schema: spec.input_schema.clone(),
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
mod tests {
    use futures_util::StreamExt as _;
    use indoc::{formatdoc, indoc};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::ProviderWire;
    use crate::test_support::test_provider_config;

    fn test_config(base_url: String, api_key: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            base_url: Some(base_url),
            api_key: api_key.map(str::to_owned),
            no_proxy: true,
            ..test_provider_config(ProviderWire::Anthropic)
        }
    }

    #[tokio::test]
    async fn streams_thinking_signature_text_tool_use_and_usage() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            event: message_start
            data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","usage":{"input_tokens":25,"cache_read_input_tokens":12,"cache_creation_input_tokens":8,"output_tokens":1}}}

            event: content_block_start
            data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Checking README..."}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-xyz"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":0}

            event: content_block_start
            data: {"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"redacted-blob"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":1}

            event: content_block_start
            data: {"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Reading file."}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":2}

            event: content_block_start
            data: {"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"tool_use_01","name":"read_file","input":{}}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"\"README.md\"}"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":3}

            event: message_delta
            data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":19,"output_tokens_details":{"thinking_tokens":7}}}

            event: message_stop
            data: {"type":"message_stop"}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-anthropic-key"))
            .and(header("anthropic-version", DEFAULT_ANTHROPIC_VERSION))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let wire = AnthropicWire::new(test_config(server.uri(), Some("test-anthropic-key")))
            .expect("wire should build");

        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: Some("Be concise.".into()),
            messages: vec![Message::user("Read README.md")],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
                deferred: false,
            }],
            max_output_tokens: Some(1024),
            reasoning_effort: Some(ReasoningEffort::High),
        };

        let mut stream = wire.stream(req).await.expect("stream should open");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("event should succeed"));
        }

        assert_eq!(
            events,
            vec![
                ResponseEvent::ReasoningDelta {
                    text: "Checking README...".into(),
                    signature: None,
                },
                ResponseEvent::ReasoningDelta {
                    text: String::new(),
                    signature: Some("sig-xyz".into()),
                },
                ResponseEvent::RedactedReasoning("redacted-blob".into()),
                ResponseEvent::TextDelta("Reading file.".into()),
                ResponseEvent::ToolCall {
                    id: "tool_use_01".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "README.md"}),
                    thought_signature: None,
                },
                ResponseEvent::Usage(Usage {
                    input_tokens: 25,
                    output_tokens: 19,
                    reasoning_tokens: 7,
                    cache_read_tokens: 12,
                    cache_write_tokens: 8,
                }),
                ResponseEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[tokio::test]
    async fn handles_max_tokens_stop_reason_and_v1_base_url() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            event: message_start
            data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}

            event: content_block_start
            data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Truncated"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":0}

            event: message_delta
            data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64}}

            event: message_stop
            data: {"type":"message_stop"}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let wire = AnthropicWire::new(test_config(format!("{}/v1/", server.uri()), Some("k")))
            .expect("wire should build");

        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: None,
            messages: vec![Message::user("Write a lot")],
            tools: Vec::new(),
            max_output_tokens: Some(64),
            reasoning_effort: None,
        };

        let mut stream = wire.stream(req).await.expect("stream should open");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("event should succeed"));
        }

        assert_eq!(
            events,
            vec![
                ResponseEvent::TextDelta("Truncated".into()),
                ResponseEvent::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 64,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
                ResponseEvent::Done(StopReason::MaxTokens),
            ]
        );
    }

    #[tokio::test]
    async fn returns_http_status_error_on_non_success_response() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string(r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#),
            )
            .mount(&server)
            .await;

        let wire = AnthropicWire::new(test_config(server.uri(), Some("bad-key")))
            .expect("wire should build");

        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: None,
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };

        let Err(err) = wire.stream(req).await else {
            panic!("401 response must fail");
        };
        match err {
            ClientError::HttpStatus { status, body } => {
                assert_eq!(status, 401);
                assert!(body.contains("authentication_error"));
            }

            other => panic!("expected HttpStatus error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tool_use_uses_initial_input_when_no_deltas_arrive() {
        let chunk = indoc! {r#"
            data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_1","name":"get_weather","input":{"city":"Tokyo"}}}

            data: {"type":"content_block_stop","index":0}

        "#};

        let events: Vec<ResponseEvent> =
            parse_sse_stream(futures_util::stream::iter([Ok::<_, ClientError>(
                chunk.as_bytes().to_vec(),
            )]))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            events,
            vec![ResponseEvent::ToolCall {
                id: "tool_1".into(),
                name: "get_weather".into(),
                arguments: serde_json::json!({"city": "Tokyo"}),
                thought_signature: None,
            }]
        );
    }

    #[tokio::test]
    async fn unclosed_tool_use_on_eof_emits_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_1","name":"read_file","input":{}}}

            data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

        "#};

        let mut events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            AnthropicSseParser::default(),
        )
        .await;
        let err = events.remove(0).unwrap_err();
        assert!(matches!(err, ClientError::StreamParse(ref msg) if msg.contains("read_file")));
    }

    #[tokio::test]
    async fn sse_error_events_format_explicit_and_missing_fields() {
        let chunk = indoc! {r#"
            data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}

            data: {"type":"error","error":{}}

        "#};

        let events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            AnthropicSseParser::default(),
        )
        .await;
        assert_eq!(events.len(), 2);

        let explicit = events[0].as_ref().unwrap_err();
        assert!(matches!(
            explicit,
            ClientError::StreamParse(msg)
                if msg == "Anthropic stream error (overloaded_error): Overloaded"
        ));

        let missing = events[1].as_ref().unwrap_err();
        assert!(matches!(
            missing,
            ClientError::StreamParse(msg)
                if msg == "Anthropic stream error (unknown_error): no error message"
        ));
    }

    #[tokio::test]
    async fn sse_start_block_initial_payloads_and_unknown_variants() {
        let chunk = indoc! {r#"
            data: {"type":"ping"}

            data: {"type":"future_event"}

            data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Initial text"}}

            data: {"type":"content_block_stop","index":0}

            data: {"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"Initial thought","signature":"sig-init"}}

            data: {"type":"content_block_stop","index":1}

            data: {"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"opaque-init"}}

            data: {"type":"content_block_stop","index":2}

            data: {"type":"content_block_start","index":3,"content_block":{"type":"redacted_thinking","data":""}}

            data: {"type":"content_block_stop","index":3}

            data: {"type":"content_block_start","index":4,"content_block":{"type":"server_tool_use","id":"srv_1"}}

            data: {"type":"content_block_delta","index":4,"delta":{"type":"citations_delta","citation":{}}}

            data: {"type":"content_block_stop","index":4}

        "#};

        let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            AnthropicSseParser::default(),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

        assert_eq!(
            events,
            vec![
                ResponseEvent::TextDelta("Initial text".into()),
                ResponseEvent::ReasoningDelta {
                    text: "Initial thought".into(),
                    signature: Some("sig-init".into()),
                },
                ResponseEvent::RedactedReasoning("opaque-init".into()),
            ]
        );
    }

    #[tokio::test]
    async fn malformed_tool_use_json_emits_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_bad","name":"broken_tool","input":{}}}

            data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

            data: {"type":"content_block_stop","index":0}

        "#};

        let mut events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            AnthropicSseParser::default(),
        )
        .await;
        assert_eq!(events.len(), 1);
        let err = events.remove(0).unwrap_err();
        assert!(matches!(
            err,
            ClientError::StreamParse(ref msg)
                if msg.contains("failed to parse tool_use input JSON for `broken_tool`")
        ));
    }

    #[tokio::test]
    async fn handles_stop_sequence_and_unknown_stop_reasons() {
        let cases = [
            ("stop_sequence", StopReason::StopSequence),
            ("pause_turn", StopReason::Other("pause_turn".into())),
        ];

        for (raw_reason, expected) in cases {
            let chunk = formatdoc! {r#"
                data: {{"type":"message_delta","delta":{{"stop_reason":"{raw_reason}"}}}}

                data: {{"type":"message_stop"}}

            "#};
            let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
                vec![chunk.into_bytes()],
                AnthropicSseParser::default(),
            )
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
            assert_eq!(events, vec![ResponseEvent::Done(expected)]);
        }
    }

    #[test]
    fn serializes_tool_result_and_thinking_replay_request() {
        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: Some("You are helpful.".into()),
            messages: vec![
                Message::user("Read Cargo.toml"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Reasoning {
                            text: "Need to inspect Cargo.toml".into(),
                            signature: Some("sig-replay".into()),
                        },
                        ContentBlock::RedactedReasoning {
                            data: "redacted-replay-blob".into(),
                        },
                        ContentBlock::ToolCall {
                            id: "tool_use_99".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "Cargo.toml"}),
                            thought_signature: None,
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        call_id: "tool_use_99".into(),
                        content: "[workspace]".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
                deferred: false,
            }],
            max_output_tokens: None,
            reasoning_effort: Some(ReasoningEffort::Max),
        };

        let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(encoded["model"], "claude-sonnet-5-5");
        assert_eq!(encoded["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(encoded["system"], "You are helpful.");
        assert_eq!(encoded["thinking"]["type"], "adaptive");
        assert_eq!(encoded["thinking"]["display"], "summarized");
        assert_eq!(encoded["output_config"]["effort"], "max");
        assert_eq!(encoded["cache_control"]["type"], "ephemeral");
        assert_eq!(encoded["stream"], true);

        let thinking = &encoded["messages"][1]["content"][0];
        assert_eq!(thinking["type"], "thinking");
        assert_eq!(thinking["thinking"], "Need to inspect Cargo.toml");
        assert_eq!(thinking["signature"], "sig-replay");

        let redacted = &encoded["messages"][1]["content"][1];
        assert_eq!(redacted["type"], "redacted_thinking");
        assert_eq!(redacted["data"], "redacted-replay-blob");

        let tool_use = &encoded["messages"][1]["content"][2];
        assert_eq!(tool_use["type"], "tool_use");
        assert_eq!(tool_use["id"], "tool_use_99");
        assert_eq!(tool_use["name"], "read_file");
        assert_eq!(tool_use["input"]["path"], "Cargo.toml");

        let tool_result = &encoded["messages"][2]["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(tool_result["tool_use_id"], "tool_use_99");
        assert_eq!(tool_result["content"], "[workspace]");
        assert_eq!(tool_result["is_error"], true);

        assert_eq!(encoded["tools"][0]["name"], "read_file");
        assert_eq!(encoded["tools"][0]["input_schema"]["type"], "object");

        let mut xhigh_req = req.clone();
        xhigh_req.reasoning_effort = Some(ReasoningEffort::Xhigh);
        let xhigh_encoded =
            serde_json::to_value(AnthropicRequest::from_request(&xhigh_req).unwrap()).unwrap();
        assert_eq!(xhigh_encoded["output_config"]["effort"], "xhigh");

        let mut off_req = req;
        off_req.reasoning_effort = Some(ReasoningEffort::Off);
        let off_encoded =
            serde_json::to_value(AnthropicRequest::from_request(&off_req).unwrap()).unwrap();
        assert_eq!(off_encoded["thinking"]["type"], "disabled");
        assert!(off_encoded["thinking"].get("display").is_none());
        assert!(off_encoded.get("output_config").is_none());
    }

    #[test]
    fn serializes_supported_attachments_and_rejects_invalid_ones() {
        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "Inspect these".into(),
                    },
                    ContentBlock::Attachment {
                        media_type: "Image/PNG".into(),
                        filename: Some("diagram.png".into()),
                        source: AttachmentSource::Base64 {
                            data: "aGVsbG8=".into(),
                        },
                    },
                    ContentBlock::Attachment {
                        media_type: "application/pdf; name=spec.pdf".into(),
                        filename: Some("spec.pdf".into()),
                        source: AttachmentSource::Base64 {
                            data: "AAAA".into(),
                        },
                    },
                ],
            }],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };

        let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
        let content = &encoded["messages"][0]["content"];
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "Inspect these");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
        assert_eq!(content[2]["type"], "document");
        assert_eq!(content[2]["source"]["type"], "base64");
        assert_eq!(content[2]["source"]["media_type"], "application/pdf");
        assert_eq!(content[2]["source"]["data"], "AAAA");

        let invalid_cases = [
            (
                "image/png",
                AttachmentSource::BlobRef {
                    sha256: "abc123".into(),
                    size_bytes: 5,
                },
            ),
            (
                "audio/mp3",
                AttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                },
            ),
            (
                "image/",
                AttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                },
            ),
        ];
        for (media_type, source) in invalid_cases {
            let invalid_req = Request {
                messages: vec![Message {
                    role: Role::User,
                    content: vec![ContentBlock::Attachment {
                        media_type: media_type.into(),
                        filename: None,
                        source,
                    }],
                }],
                ..req.clone()
            };
            let err = AnthropicRequest::from_request(&invalid_req).expect_err(media_type);
            assert!(
                matches!(err, ClientError::UnsupportedContent(_)),
                "media_type={media_type}"
            );
        }
    }
}
