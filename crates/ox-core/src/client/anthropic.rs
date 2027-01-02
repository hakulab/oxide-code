//! Native Anthropic Messages streaming wire implementation.

use std::collections::{HashSet, VecDeque};

use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::client::auth::{AuthPluginRegistry, CredentialCache};
use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, post_sse, serialize_with_extra_body,
    sse_event_stream_from_bytes,
};
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::{ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the Anthropic Messages API.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Default `anthropic-version` header sent with every request.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Default `max_tokens` sent when [`Request::max_output_tokens`] is `None`.
pub const DEFAULT_MAX_TOKENS: u32 = 32_768;

/// Streaming client for the native Anthropic Messages API.
#[derive(Debug, Clone)]
pub struct AnthropicWire {
    http: reqwest::Client,
    config: ProviderConfig,
    credentials: CredentialCache,
}

impl AnthropicWire {
    /// Creates a new [`AnthropicWire`] from a [`ProviderConfig`].
    #[cfg(test)]
    pub(super) fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        Self::with_auth(None, config, None)
    }

    /// Creates a new [`AnthropicWire`] with an optional provider name and [`AuthPluginRegistry`].
    pub(super) fn with_auth(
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
        })
    }

    fn endpoint(&self, dynamic_base_url: Option<&str>) -> String {
        let base = self
            .config
            .base_url
            .as_deref()
            .or(dynamic_base_url)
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
        post_sse(
            &self.http,
            &self.config,
            &self.credentials,
            |auth| {
                let url = self.endpoint(auth.base_url.as_deref());
                let wire_req = AnthropicRequest::from_request(&req)?;
                let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
                Ok((url, body))
            },
            AnthropicSseParser::default(),
        )
        .await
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

struct ActiveToolUse {
    id: String,
    name: String,
    initial_input: Option<Value>,
    input_buf: String,
    server_extra: Option<Map<String, Value>>,
}

#[derive(Default)]
struct AnthropicSseParser {
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    stop_reason: Option<StopReason>,
    active_tool_use: Option<ActiveToolUse>,
    active_thinking_signature: String,
    saw_terminal: bool,
}

impl SseParser for AnthropicSseParser {
    const PROVIDER: &'static str = "Anthropic";
    type Event = AnthropicSseEvent;

    fn on_event(
        &mut self,
        _event_name: Option<&str>,
        event: Self::Event,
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
            AnthropicSseEvent::MessageStop => {
                self.saw_terminal = true;
                self.handle_message_stop(pending);
            }
            AnthropicSseEvent::Error { error } => {
                self.saw_terminal = true;
                Self::handle_error(&error, pending);
            }
            AnthropicSseEvent::Ping | AnthropicSseEvent::Other => {}
        }
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        if let Some(ActiveToolUse {
            name, server_extra, ..
        }) = self.active_tool_use.take()
        {
            let kind = if server_extra.is_some() {
                "server_tool_use"
            } else {
                "tool_use"
            };
            pending.push_back(Err(ClientError::StreamParse(format!(
                "stream ended with unclosed {kind} block `{name}`"
            ))));
        } else if !self.saw_terminal {
            pending.push_back(Err(ClientError::StreamParse(
                "stream ended unexpectedly before completion".into(),
            )));
        }
    }
}

impl AnthropicSseParser {
    fn handle_message_start(&mut self, message: Option<AnthropicMessageStart>) {
        if let Some(usage) = message.and_then(|m| m.usage) {
            self.input_tokens = usage.input.unwrap_or(0);
            self.cache_read_tokens = usage.cache_read.unwrap_or(0);
            self.cache_write_tokens = usage.cache_creation.unwrap_or(0);
        }
    }

    fn handle_content_block_start(
        &mut self,
        content_block: Value,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        self.flush_active_thinking_signature(pending);
        self.active_tool_use = None;

        let Value::Object(mut obj) = content_block else {
            return;
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };

        match kind.as_str() {
            "text" => {
                if let Some(text) = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    pending.push_back(Ok(ResponseEvent::TextDelta(text.to_owned())));
                }
                if let Some(citations) = obj.get("citations").and_then(Value::as_array) {
                    for citation in citations {
                        pending.push_back(Ok(ResponseEvent::Citation(citation.clone())));
                    }
                }
            }

            "thinking" => {
                let text = obj
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let signature = obj
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(sig) = signature {
                    pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                        text,
                        signature: Some(sig),
                    }));
                } else if !text.is_empty() {
                    pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                        text,
                        signature: None,
                    }));
                }
            }

            "redacted_thinking" => {
                if let Some(data) = obj
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    pending.push_back(Ok(ResponseEvent::RedactedReasoning(data.to_owned())));
                }
            }

            "tool_use" => {
                let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_owned) else {
                    return;
                };
                let Some(name) = obj.get("name").and_then(Value::as_str).map(str::to_owned) else {
                    return;
                };
                let input = obj.remove("input");
                self.active_tool_use = Some(ActiveToolUse {
                    id,
                    name,
                    initial_input: input,
                    input_buf: String::new(),
                    server_extra: None,
                });
            }

            "server_tool_use" => self.start_server_tool_use(obj),

            other if other.ends_with("_tool_result") => {
                Self::emit_server_tool_result(obj, pending);
            }

            _ => {}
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
                self.active_thinking_signature.push_str(&signature);
            }

            AnthropicDelta::InputJsonDelta { partial_json } => {
                if let Some(tool_use) = &mut self.active_tool_use {
                    tool_use.input_buf.push_str(&partial_json);
                }
            }

            AnthropicDelta::CitationsDelta { citation } => {
                pending.push_back(Ok(ResponseEvent::Citation(citation)));
            }

            AnthropicDelta::Other => {}
        }
    }

    fn handle_content_block_stop(
        &mut self,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        self.flush_active_thinking_signature(pending);
        if let Some(ActiveToolUse {
            id,
            name,
            initial_input,
            input_buf,
            server_extra,
        }) = self.active_tool_use.take()
        {
            let kind = if server_extra.is_some() {
                "server_tool_use"
            } else {
                "tool_use"
            };
            let trimmed = input_buf.trim();
            let parsed = if trimmed.is_empty() {
                Ok(initial_input.unwrap_or_else(|| Value::Object(Map::new())))
            } else {
                serde_json::from_str::<Value>(trimmed).map_err(|err| {
                    ClientError::StreamParse(format!(
                        "failed to parse {kind} input JSON for `{name}`: {err}"
                    ))
                })
            };
            match (parsed, server_extra) {
                (Ok(input), Some(extra)) => {
                    pending.push_back(Ok(ResponseEvent::ServerToolUse {
                        id,
                        name,
                        input,
                        wire: Some(ProviderWire::Anthropic),
                        extra,
                    }));
                }
                (Ok(arguments), None) => {
                    pending.push_back(Ok(ResponseEvent::ToolCall {
                        id,
                        name,
                        arguments,
                        thought_signature: None,
                    }));
                }
                (Err(err), _) => pending.push_back(Err(err)),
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
                "pause_turn" => StopReason::PauseTurn,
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
        self.flush_active_thinking_signature(pending);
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

    fn flush_active_thinking_signature(
        &mut self,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if !self.active_thinking_signature.is_empty() {
            let signature = std::mem::take(&mut self.active_thinking_signature);
            pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some(signature),
            }));
        }
    }

    fn start_server_tool_use(&mut self, mut obj: Map<String, Value>) {
        let Some(id) = obj.remove("id").and_then(|v| v.as_str().map(str::to_owned)) else {
            return;
        };
        let Some(name) = obj
            .remove("name")
            .and_then(|v| v.as_str().map(str::to_owned))
        else {
            return;
        };
        let input = obj.remove("input");
        _ = obj.remove("type");
        self.active_tool_use = Some(ActiveToolUse {
            id,
            name,
            initial_input: input,
            input_buf: String::new(),
            server_extra: Some(obj),
        });
    }

    fn emit_server_tool_result(
        mut obj: Map<String, Value>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let Some(tool_use_id) = obj
            .remove("tool_use_id")
            .and_then(|v| v.as_str().map(str::to_owned))
        else {
            return;
        };
        let content = obj.remove("content").unwrap_or(Value::Null);
        let is_error = obj
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                content
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with("_error"))
            });
        pending.push_back(Ok(ResponseEvent::ServerToolResult {
            tool_use_id,
            content,
            is_error,
            wire: Some(ProviderWire::Anthropic),
            extra: obj,
        }));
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
    tools: Vec<AnthropicToolEntry<'a>>,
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
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Xhigh => "xhigh",
                ReasoningEffort::Max => "max",
            };
            Some(AnthropicOutputConfig { effort })
        });

        let allow_server_tools = !req.server_tools.is_empty();
        let resolved_server_ids = if allow_server_tools {
            collect_resolved_server_tool_ids(&req.messages)
        } else {
            HashSet::new()
        };
        let trailing_assistant_start = req
            .messages
            .iter()
            .rposition(|msg| msg.role != Role::Assistant)
            .map_or(0, |idx| idx + 1);

        let mut messages = Vec::with_capacity(req.messages.len());
        for (idx, msg) in req.messages.iter().enumerate() {
            let ctx = ServerToolReplayContext {
                allow_server_tools,
                allow_unfinished_server_use: idx >= trailing_assistant_start,
                resolved_server_ids: &resolved_server_ids,
            };
            if let Some(converted) = AnthropicMessage::from_message(msg, ctx)? {
                messages.push(converted);
            }
        }

        let mut tools: Vec<AnthropicToolEntry<'a>> = req
            .tools
            .iter()
            .map(|spec| AnthropicToolEntry::Client(AnthropicTool::from_spec(spec)))
            .collect();
        tools.extend(req.server_tools.iter().map(AnthropicToolEntry::Server));

        Ok(Self {
            model: req.model.as_str(),
            max_tokens: req.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            system: req.system.as_deref(),
            messages,
            tools,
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

#[derive(Clone, Copy)]
struct ServerToolReplayContext<'a> {
    allow_server_tools: bool,
    allow_unfinished_server_use: bool,
    resolved_server_ids: &'a HashSet<&'a str>,
}

impl<'a> AnthropicMessage<'a> {
    fn from_message(
        msg: &'a Message,
        ctx: ServerToolReplayContext<'_>,
    ) -> Result<Option<Self>, ClientError> {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let mut content = Vec::with_capacity(msg.content.len());
        for block in &msg.content {
            if let Some(converted) = AnthropicContentBlock::from_block(block, ctx)? {
                content.push(converted);
            }
        }
        if content.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self { role, content }))
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AnthropicContentBlock<'a> {
    Typed(AnthropicTypedBlock<'a>),
    Raw(Value),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicTypedBlock<'a> {
    Text {
        text: &'a str,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        citations: Vec<&'a Value>,
    },
    Image {
        source: AnthropicBase64Source<'a>,
    },
    Document {
        source: AnthropicBase64Source<'a>,
    },
    Thinking {
        thinking: &'a str,
        signature: &'a str,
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
    fn from_block(
        block: &'a ContentBlock,
        ctx: ServerToolReplayContext<'_>,
    ) -> Result<Option<Self>, ClientError> {
        match block {
            ContentBlock::Text { text, citations } => {
                if text.is_empty() {
                    return Ok(None);
                }
                let wire_citations = if ctx.allow_server_tools {
                    citations
                        .iter()
                        .filter(|citation| is_anthropic_citation(citation))
                        .collect()
                } else {
                    Vec::new()
                };
                Ok(Some(Self::Typed(AnthropicTypedBlock::Text {
                    text: text.as_str(),
                    citations: wire_citations,
                })))
            }
            ContentBlock::Attachment {
                media_type, source, ..
            } => Self::from_attachment(media_type, source).map(Some),
            ContentBlock::Reasoning {
                text,
                signature: Some(signature),
            } => Ok(Some(Self::Typed(AnthropicTypedBlock::Thinking {
                thinking: text.as_str(),
                signature: signature.as_str(),
            }))),
            ContentBlock::Reasoning {
                signature: None, ..
            } => Ok(None),
            ContentBlock::RedactedReasoning { data } => {
                Ok(Some(Self::Typed(AnthropicTypedBlock::RedactedThinking {
                    data: data.as_str(),
                })))
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature: _,
            } => Ok(Some(Self::Typed(AnthropicTypedBlock::ToolUse {
                id: id.as_str(),
                name: name.as_str(),
                input: arguments,
            }))),
            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => Ok(Some(Self::Typed(AnthropicTypedBlock::ToolResult {
                tool_use_id: call_id.as_str(),
                content: content.as_str(),
                is_error: *is_error,
            }))),
            ContentBlock::ServerToolUse {
                id,
                name,
                input,
                wire,
                extra,
            } => Ok(Self::from_server_tool_use(
                id, name, input, *wire, extra, ctx,
            )),
            ContentBlock::ServerToolResult {
                tool_use_id,
                content,
                is_error: _,
                wire,
                extra,
            } => Ok(Self::from_server_tool_result(
                tool_use_id,
                content,
                *wire,
                extra,
                ctx,
            )),
        }
    }

    fn from_attachment(
        media_type: &str,
        source: &'a crate::message::AttachmentSource,
    ) -> Result<Self, ClientError> {
        let (normalized, data) = extract_base64_attachment("Anthropic", media_type, source)?;
        let source = AnthropicBase64Source {
            kind: "base64",
            media_type: normalized.clone(),
            data,
        };
        if normalized.starts_with("image/") {
            Ok(Self::Typed(AnthropicTypedBlock::Image { source }))
        } else if normalized == "application/pdf" {
            Ok(Self::Typed(AnthropicTypedBlock::Document { source }))
        } else {
            Err(ClientError::UnsupportedContent(format!(
                "unsupported attachment media type `{media_type}` on the Anthropic wire"
            )))
        }
    }

    fn from_server_tool_use(
        id: &str,
        name: &str,
        input: &Value,
        wire: Option<ProviderWire>,
        extra: &Map<String, Value>,
        ctx: ServerToolReplayContext<'_>,
    ) -> Option<Self> {
        let wire_ok = wire.is_none() || wire == Some(ProviderWire::Anthropic);
        let resolved_ok = ctx.allow_unfinished_server_use || ctx.resolved_server_ids.contains(id);
        if !ctx.allow_server_tools || !wire_ok || !resolved_ok {
            return None;
        }
        let mut obj = extra.clone();
        obj.insert(
            "type".to_owned(),
            Value::String("server_tool_use".to_owned()),
        );
        obj.insert("id".to_owned(), Value::String(id.to_owned()));
        obj.insert("name".to_owned(), Value::String(name.to_owned()));
        obj.insert("input".to_owned(), input.clone());
        Some(Self::Raw(Value::Object(obj)))
    }

    fn from_server_tool_result(
        tool_use_id: &str,
        content: &Value,
        wire: Option<ProviderWire>,
        extra: &Map<String, Value>,
        ctx: ServerToolReplayContext<'_>,
    ) -> Option<Self> {
        let wire_ok = wire.is_none() || wire == Some(ProviderWire::Anthropic);
        if !ctx.allow_server_tools || !wire_ok || !ctx.resolved_server_ids.contains(tool_use_id) {
            return None;
        }
        let mut obj = extra.clone();
        obj.entry("type".to_owned())
            .or_insert_with(|| Value::String("web_search_tool_result".to_owned()));
        obj.insert(
            "tool_use_id".to_owned(),
            Value::String(tool_use_id.to_owned()),
        );
        obj.insert("content".to_owned(), content.clone());
        Some(Self::Raw(Value::Object(obj)))
    }
}

fn is_anthropic_citation(citation: &Value) -> bool {
    if citation.get("encrypted_index").is_some() {
        return true;
    }
    matches!(
        citation.get("type").and_then(Value::as_str),
        Some(
            "char_location"
                | "page_location"
                | "content_block_location"
                | "web_search_result_location"
                | "search_result_location"
        )
    )
}

fn collect_resolved_server_tool_ids(messages: &[Message]) -> HashSet<&str> {
    let mut use_ids = HashSet::new();
    let mut result_ids = HashSet::new();
    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::ServerToolUse { id, .. } => {
                    _ = use_ids.insert(id.as_str());
                }
                ContentBlock::ServerToolResult { tool_use_id, .. } => {
                    _ = result_ids.insert(tool_use_id.as_str());
                }
                _ => {}
            }
        }
    }
    use_ids.intersection(&result_ids).copied().collect()
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AnthropicToolEntry<'a> {
    Client(AnthropicTool<'a>),
    Server(&'a Value),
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
        content_block: Value,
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
    CitationsDelta {
        citation: Value,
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
pub(crate) fn serialize_request_json(req: &Request) -> Result<String, ClientError> {
    let wire_req = AnthropicRequest::from_request(req)?;
    let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
    serde_json::to_string(&body).map_err(|err| ClientError::StreamParse(err.to_string()))
}

#[cfg(test)]
mod tests;
