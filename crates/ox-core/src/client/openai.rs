//! OpenAI Responses API streaming wire implementation.

use std::collections::VecDeque;

use async_trait::async_trait;
use futures_util::Stream;
use ox_protocol::plugin::ProviderWireHints;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::client::auth::{AuthPluginRegistry, CredentialCache};
use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, post_sse, serialize_with_extra_body,
    sse_event_stream_from_bytes,
};
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the OpenAI API.
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

const DEFAULT_REQUIRED_INSTRUCTIONS: &str = "You are a helpful assistant.";

/// Streaming client for the OpenAI Responses API.
#[derive(Debug, Clone)]
pub struct OpenAiWire {
    http: reqwest::Client,
    config: ProviderConfig,
    credentials: CredentialCache,
}

impl OpenAiWire {
    /// Creates a new [`OpenAiWire`] from a [`ProviderConfig`].
    #[cfg(test)]
    pub(super) fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        Self::with_auth(None, config, None)
    }

    /// Creates a new [`OpenAiWire`] with an optional provider name and [`AuthPluginRegistry`].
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
        format!("{base}/responses")
    }
}

#[async_trait]
impl Wire for OpenAiWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        post_sse(
            &self.http,
            &self.config,
            &self.credentials,
            |auth| {
                let url = self.endpoint(auth.base_url.as_deref());
                let wire_req = ResponsesRequest::from_request(&req, auth.wire_hints)?;
                let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
                Ok((url, body))
            },
            OpenAiSseParser::default(),
        )
        .await
    }
}

/// Parses a byte chunk stream of OpenAI Responses SSE frames into [`ResponseEvent`] items.
pub fn parse_sse_stream<S, B, E>(byte_stream: S) -> EventStream
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
{
    sse_event_stream_from_bytes(byte_stream, OpenAiSseParser::default())
}

#[derive(Default)]
struct OpenAiSseParser {
    saw_tool_call: bool,
    saw_streamed_annotations: bool,
    saw_terminal: bool,
}

impl SseParser for OpenAiSseParser {
    const PROVIDER: &'static str = "OpenAI";
    type Event = ResponsesStreamEvent;

    fn on_event(
        &mut self,
        event_name: Option<&str>,
        event: Self::Event,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let effective_kind = event
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(event_name);
        match effective_kind {
            Some("response.output_text.delta") => {
                Self::handle_output_text_delta(event.delta, pending);
            }
            Some("response.output_text.annotation.added") => {
                self.handle_annotation_added(event.annotation, pending);
            }
            Some("response.reasoning_summary_text.delta") => {
                Self::handle_reasoning_summary_delta(event.delta, pending);
            }
            Some("response.output_item.done") => self.handle_output_item_done(event.item, pending),
            Some("response.completed") => {
                self.saw_terminal = true;
                self.handle_response_completed(event.response, pending);
            }
            Some("response.incomplete") => {
                self.saw_terminal = true;
                Self::handle_response_incomplete(event.response, pending);
            }
            Some("response.failed") => {
                self.saw_terminal = true;
                Self::handle_response_failed(event.response, pending);
            }
            Some("error") => {
                self.saw_terminal = true;
                Self::handle_error(event.error, event.message.as_deref(), pending);
            }
            _ if event.error.is_some() => {
                self.saw_terminal = true;
                Self::handle_error(event.error, event.message.as_deref(), pending);
            }
            None => {
                tracing::debug!("ignoring typeless OpenAI Responses SSE metadata frame");
            }
            Some(_) => {}
        }
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        if !self.saw_terminal {
            pending.push_back(Err(ClientError::StreamParse(
                "stream ended unexpectedly before completion".into(),
            )));
        }
    }
}

impl OpenAiSseParser {
    fn handle_output_text_delta(
        delta: Option<String>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(delta) = delta
            && !delta.is_empty()
        {
            pending.push_back(Ok(ResponseEvent::TextDelta(delta)));
        }
    }

    fn handle_annotation_added(
        &mut self,
        annotation: Option<Value>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(annotation) = annotation {
            self.saw_streamed_annotations = true;
            pending.push_back(Ok(ResponseEvent::Citation(annotation)));
        }
    }

    fn handle_reasoning_summary_delta(
        delta: Option<String>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(delta) = delta
            && !delta.is_empty()
        {
            pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                text: delta,
                signature: None,
            }));
        }
    }

    fn handle_output_item_done(
        &mut self,
        item: Option<Value>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let Some(raw_item) = item else {
            return;
        };
        let Some(kind) = raw_item
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        match kind.as_str() {
            "function_call" => {
                if let Ok(parsed) = serde_json::from_value::<ResponsesOutputItem>(raw_item) {
                    self.emit_function_call(parsed, pending);
                }
            }
            "reasoning" => {
                if let Ok(parsed) = serde_json::from_value::<ResponsesOutputItem>(raw_item) {
                    Self::emit_reasoning(parsed, pending);
                }
            }
            "message" => {
                if !self.saw_streamed_annotations {
                    Self::emit_message_annotations(&raw_item, pending);
                }
            }
            other if other.ends_with("_call") => {
                Self::emit_server_tool_item(&kind, &raw_item, pending);
            }
            _ => {}
        }
    }

    fn handle_response_completed(
        &self,
        response: Option<ResponsesCompletedBody>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let mut stop_reason = if self.saw_tool_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };

        if let Some(resp) = response {
            Self::emit_usage(resp.usage, pending);
            if !self.saw_tool_call
                && resp
                    .incomplete_details
                    .as_ref()
                    .and_then(|d| d.reason.as_deref())
                    == Some("max_output_tokens")
            {
                stop_reason = StopReason::MaxTokens;
            }
        }

        pending.push_back(Ok(ResponseEvent::Done(stop_reason)));
    }

    fn handle_response_incomplete(
        response: Option<ResponsesCompletedBody>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let reason = response
            .as_ref()
            .and_then(|r| r.incomplete_details.as_ref())
            .and_then(|d| d.reason.as_deref());
        let stop_reason = match reason {
            Some("max_output_tokens") => StopReason::MaxTokens,
            Some(other) => StopReason::Other(other.to_owned()),
            None => StopReason::Other("incomplete".into()),
        };

        Self::emit_usage(response.and_then(|r| r.usage), pending);
        pending.push_back(Ok(ResponseEvent::Done(stop_reason)));
    }

    fn handle_response_failed(
        response: Option<ResponsesCompletedBody>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let msg = response
            .and_then(|r| r.error)
            .and_then(ResponsesErrorField::into_message)
            .unwrap_or_else(|| "OpenAI response failed".into());
        pending.push_back(Err(ClientError::StreamParse(msg)));
    }

    fn handle_error(
        error: Option<ResponsesErrorField>,
        message: Option<&str>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let msg = error
            .and_then(ResponsesErrorField::into_message)
            .or_else(|| message.and_then(non_empty))
            .unwrap_or_else(|| "OpenAI stream error".into());
        pending.push_back(Err(ClientError::StreamParse(msg)));
    }

    fn emit_function_call(
        &mut self,
        item: ResponsesOutputItem,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let Some(id) = item.call_id.filter(|s| !s.is_empty()) else {
            pending.push_back(Err(ClientError::StreamParse(
                "function_call item missing non-empty call_id".into(),
            )));
            return;
        };
        let Some(name) = item.name.filter(|s| !s.is_empty()) else {
            pending.push_back(Err(ClientError::StreamParse(
                "function_call item missing non-empty name".into(),
            )));
            return;
        };
        self.saw_tool_call = true;
        let raw_args = item.arguments.as_deref().unwrap_or("");
        let arguments = if raw_args.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            match serde_json::from_str::<Value>(raw_args) {
                Ok(val) => val,
                Err(err) => {
                    pending.push_back(Err(ClientError::StreamParse(format!(
                        "failed to parse function_call arguments: {err}"
                    ))));
                    return;
                }
            }
        };
        pending.push_back(Ok(ResponseEvent::ToolCall {
            id,
            name,
            arguments,
            thought_signature: None,
        }));
    }

    fn emit_reasoning(
        item: ResponsesOutputItem,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(data) = item.encrypted_content
            && !data.is_empty()
        {
            pending.push_back(Ok(ResponseEvent::RedactedReasoning(data)));
        }
    }

    fn emit_message_annotations(
        item: &Value,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            return;
        };
        for part in parts {
            if let Some(annotations) = part.get("annotations").and_then(Value::as_array) {
                for annotation in annotations {
                    pending.push_back(Ok(ResponseEvent::Citation(annotation.clone())));
                }
            }
        }
    }

    fn emit_server_tool_item(
        kind: &str,
        raw_item: &Value,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let id = raw_item
            .get("id")
            .or_else(|| raw_item.get("call_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(kind)
            .to_owned();
        let input = raw_item
            .get("action")
            .cloned()
            .or_else(|| raw_item.get("arguments").cloned())
            .unwrap_or_else(|| Value::Object(Map::new()));
        let status = raw_item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let is_error = status == "failed" || raw_item.get("error").is_some_and(|v| !v.is_null());

        let mut use_extra = Map::new();
        use_extra.insert("type".to_owned(), Value::String(kind.to_owned()));

        pending.push_back(Ok(ResponseEvent::ServerToolUse {
            id: id.clone(),
            name: kind.to_owned(),
            input,
            wire: Some(ProviderWire::OpenAi),
            extra: use_extra,
        }));

        let mut result_content = Map::new();
        result_content.insert("status".to_owned(), Value::String(status.to_owned()));
        if let Some(action) = raw_item.get("action") {
            result_content.insert("action".to_owned(), action.clone());
        }
        if let Some(output) = raw_item.get("output") {
            result_content.insert("output".to_owned(), output.clone());
        }
        if let Some(error) = raw_item.get("error") {
            result_content.insert("error".to_owned(), error.clone());
        }
        let mut result_extra = Map::new();
        result_extra.insert("type".to_owned(), Value::String(kind.to_owned()));

        pending.push_back(Ok(ResponseEvent::ServerToolResult {
            tool_use_id: id,
            content: Value::Object(result_content),
            is_error,
            wire: Some(ProviderWire::OpenAi),
            extra: result_extra,
        }));
    }

    fn emit_usage(
        usage: Option<ResponsesUsage>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(usage) = usage {
            let cache_read_tokens = usage
                .input_tokens_details
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0);
            pending.push_back(Ok(ResponseEvent::Usage(Usage {
                input_tokens: usage
                    .input_tokens
                    .unwrap_or(0)
                    .saturating_sub(cache_read_tokens),
                output_tokens: usage.output_tokens.unwrap_or(0),
                reasoning_tokens: usage
                    .output_tokens_details
                    .and_then(|d| d.reasoning_tokens)
                    .unwrap_or(0),
                cache_read_tokens,
                cache_write_tokens: 0,
            })));
        }
    }
}

#[derive(Debug, Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: Vec<ResponsesInputItem<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponsesToolEntry<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoning>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    store: bool,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct ResponsesReasoning {
    effort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

impl<'a> ResponsesRequest<'a> {
    fn from_request(req: &'a Request, hints: ProviderWireHints) -> Result<Self, ClientError> {
        let mut input = Vec::new();
        for msg in &req.messages {
            push_message_items(msg, &mut input)?;
        }

        let mut tools: Vec<ResponsesToolEntry<'a>> = req
            .tools
            .iter()
            .map(|spec| ResponsesToolEntry::Client(ResponsesTool::from_spec(spec)))
            .collect();
        tools.extend(req.server_tools.iter().map(ResponsesToolEntry::Server));
        let reasoning = req.reasoning_effort.map(|effort| {
            let effort = match effort {
                ReasoningEffort::Off => {
                    return ResponsesReasoning {
                        effort: "none",
                        summary: None,
                    };
                }
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Xhigh => "xhigh",
                ReasoningEffort::Max => "max",
            };
            ResponsesReasoning {
                effort,
                summary: Some("auto"),
            }
        });
        let include = match req.reasoning_effort {
            Some(effort) if effort != ReasoningEffort::Off => {
                vec!["reasoning.encrypted_content"]
            }
            _ => Vec::new(),
        };
        let instructions = if hints.require_instructions {
            Some(
                req.system
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or(DEFAULT_REQUIRED_INSTRUCTIONS),
            )
        } else {
            req.system.as_deref()
        };
        let max_output_tokens = if hints.omit_max_output_tokens {
            None
        } else {
            req.max_output_tokens
        };

        Ok(Self {
            model: req.model.as_str(),
            instructions,
            input,
            tools,
            max_output_tokens,
            reasoning,
            include,
            prompt_cache_key: req.prompt_cache_key.as_deref().filter(|k| !k.is_empty()),
            store: false,
            stream: true,
        })
    }
}

fn push_message_items<'a>(
    msg: &'a Message,
    out: &mut Vec<ResponsesInputItem<'a>>,
) -> Result<(), ClientError> {
    let role = match msg.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };

    let has_attachment = msg
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Attachment { .. }));
    let mut parts: Vec<ResponsesContentPart<'a>> = Vec::new();

    for block in &msg.content {
        match block {
            ContentBlock::Text { text, .. } => {
                if has_attachment {
                    parts.push(ResponsesContentPart::Text {
                        text: text.as_str(),
                    });
                } else {
                    out.push(ResponsesInputItem::Message {
                        role,
                        content: ResponsesMessageContent::Text(text.as_str()),
                    });
                }
            }

            ContentBlock::Attachment {
                media_type,
                filename,
                source,
            } => {
                parts.push(ResponsesContentPart::from_attachment(
                    media_type,
                    filename.as_deref(),
                    source,
                )?);
            }

            // `store: false` requests are stateless, so server-generated server-tool items are
            // omitted from outbound input to avoid HTTP 400 "Item not found" errors.
            ContentBlock::Reasoning { .. }
            | ContentBlock::ServerToolUse { .. }
            | ContentBlock::ServerToolResult { .. } => {}

            ContentBlock::RedactedReasoning { data } => {
                flush_parts(role, &mut parts, out);
                out.push(ResponsesInputItem::Reasoning {
                    summary: Vec::new(),
                    encrypted_content: data.as_str(),
                });
            }

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature: _,
            } => {
                flush_parts(role, &mut parts, out);
                out.push(ResponsesInputItem::FunctionCall {
                    call_id: id.as_str(),
                    name: name.as_str(),
                    arguments: arguments.to_string(),
                    status: "completed",
                });
            }

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error: _,
            } => {
                flush_parts(role, &mut parts, out);
                out.push(ResponsesInputItem::FunctionCallOutput {
                    call_id: call_id.as_str(),
                    output: content.as_str(),
                });
            }
        }
    }

    flush_parts(role, &mut parts, out);

    Ok(())
}

fn flush_parts<'a>(
    role: &'static str,
    parts: &mut Vec<ResponsesContentPart<'a>>,
    out: &mut Vec<ResponsesInputItem<'a>>,
) {
    if !parts.is_empty() {
        out.push(ResponsesInputItem::Message {
            role,
            content: ResponsesMessageContent::Parts(std::mem::take(parts)),
        });
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesInputItem<'a> {
    Message {
        role: &'static str,
        content: ResponsesMessageContent<'a>,
    },
    Reasoning {
        summary: Vec<Value>,
        encrypted_content: &'a str,
    },
    FunctionCall {
        call_id: &'a str,
        name: &'a str,
        arguments: String,
        status: &'static str,
    },
    FunctionCallOutput {
        call_id: &'a str,
        output: &'a str,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponsesMessageContent<'a> {
    Text(&'a str),
    Parts(Vec<ResponsesContentPart<'a>>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ResponsesContentPart<'a> {
    #[serde(rename = "input_text")]
    Text { text: &'a str },
    #[serde(rename = "input_image")]
    Image { image_url: String },
    #[serde(rename = "input_file")]
    File {
        filename: &'a str,
        file_data: String,
    },
}

impl<'a> ResponsesContentPart<'a> {
    fn from_attachment(
        media_type: &str,
        filename: Option<&'a str>,
        source: &'a AttachmentSource,
    ) -> Result<Self, ClientError> {
        let (normalized, data) = extract_base64_attachment("OpenAI", media_type, source)?;
        if normalized.starts_with("image/") {
            Ok(Self::Image {
                image_url: format!("data:{normalized};base64,{data}"),
            })
        } else if normalized == "application/pdf" {
            Ok(Self::File {
                filename: filename.unwrap_or("attachment.pdf"),
                file_data: format!("data:application/pdf;base64,{data}"),
            })
        } else {
            Err(ClientError::UnsupportedContent(format!(
                "unsupported attachment media type `{media_type}` on the OpenAI wire"
            )))
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponsesToolEntry<'a> {
    Client(ResponsesTool<'a>),
    Server(&'a Value),
}

#[derive(Debug, Serialize)]
struct ResponsesTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> ResponsesTool<'a> {
    fn from_spec(spec: &'a ToolSpec) -> Self {
        Self {
            kind: "function",
            name: spec.name.as_str(),
            description: spec.description.as_str(),
            parameters: &spec.input_schema,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesStreamEvent {
    #[serde(rename = "type")]
    kind: Option<String>,
    delta: Option<String>,
    annotation: Option<Value>,
    item: Option<Value>,
    response: Option<ResponsesCompletedBody>,
    error: Option<ResponsesErrorField>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesOutputItem {
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    encrypted_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesCompletedBody {
    usage: Option<ResponsesUsage>,
    incomplete_details: Option<ResponsesIncompleteDetails>,
    error: Option<ResponsesErrorField>,
}

#[derive(Debug, Deserialize)]
struct ResponsesUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<ResponsesInputTokensDetails>,
    output_tokens_details: Option<ResponsesOutputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct ResponsesInputTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ResponsesOutputTokensDetails {
    reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ResponsesIncompleteDetails {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesErrorField {
    Detail(ResponsesErrorDetail),
    Message(String),
}

impl ResponsesErrorField {
    fn into_message(self) -> Option<String> {
        match self {
            Self::Detail(detail) => detail.into_message(),
            Self::Message(msg) => non_empty(&msg),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesErrorDetail {
    message: Option<String>,
    code: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl ResponsesErrorDetail {
    fn into_message(self) -> Option<String> {
        self.message
            .as_deref()
            .and_then(non_empty)
            .or_else(|| self.code.as_deref().and_then(non_empty))
            .or_else(|| self.kind.as_deref().and_then(non_empty))
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
pub(crate) fn serialize_request_json(req: &Request) -> Result<String, ClientError> {
    let wire_req = ResponsesRequest::from_request(req, ProviderWireHints::default())?;
    let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
    serde_json::to_string(&body).map_err(|err| ClientError::StreamParse(err.to_string()))
}

#[cfg(test)]
mod tests;
