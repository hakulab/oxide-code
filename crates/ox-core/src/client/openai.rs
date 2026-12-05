//! `OpenAI` Responses API streaming wire implementation.

use std::collections::VecDeque;

use async_trait::async_trait;
use futures_util::Stream;
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, has_extra_header, normalize_media_type, resolve_credential,
    send_with_retry, sse_event_stream, sse_event_stream_from_bytes,
};
use crate::config::ProviderConfig;
use crate::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the `OpenAI` API.
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Streaming client for the `OpenAI` Responses API.
#[derive(Debug, Clone)]
pub struct OpenAiWire {
    http: reqwest::Client,
    config: ProviderConfig,
}

impl OpenAiWire {
    /// Creates a new [`OpenAiWire`] from a [`ProviderConfig`].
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
        format!("{base}/responses")
    }
}

#[async_trait]
impl Wire for OpenAiWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint();
        let body = ResponsesRequest::from_request(&req)?;

        let has_auth_header = has_extra_header(&self.config, "authorization");

        let auth_header = if !has_auth_header
            && let Some(credential) = resolve_credential(&self.config, "OPENAI_API_KEY").await?
        {
            Some(super::header_value(
                AUTHORIZATION.as_str(),
                &format!("Bearer {credential}"),
            )?)
        } else {
            None
        };

        let response = send_with_retry(&self.config, || {
            let mut request = self.http.post(&url).json(&body);
            if let Some(value) = &auth_header {
                request = request.header(AUTHORIZATION, value.clone());
            }
            request
        })
        .await?;

        Ok(sse_event_stream(response, OpenAiSseParser::default()))
    }
}

/// Parses a byte chunk stream of `OpenAI` Responses SSE frames into [`ResponseEvent`] items.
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
}

impl SseParser for OpenAiSseParser {
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match serde_json::from_str::<ResponsesStreamEvent>(payload) {
            Ok(event) => self.emit_event(event, pending),

            Err(err) => pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse OpenAI SSE event: {err}"
            )))),
        }
    }
}

impl OpenAiSseParser {
    fn emit_event(
        &mut self,
        event: ResponsesStreamEvent,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match event.kind.as_str() {
            "response.output_text.delta" => Self::handle_output_text_delta(event.delta, pending),
            "response.reasoning_summary_text.delta" => {
                Self::handle_reasoning_summary_delta(event.delta, pending);
            }
            "response.output_item.done" => self.handle_output_item_done(event.item, pending),
            "response.completed" => self.handle_response_completed(event.response, pending),
            "response.incomplete" => Self::handle_response_incomplete(event.response, pending),
            "response.failed" => Self::handle_response_failed(event.response, pending),
            "error" => Self::handle_error(event.error, event.message, pending),
            _ => {}
        }
    }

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
        item: Option<ResponsesOutputItem>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let Some(item) = item else {
            return;
        };
        match item.kind.as_str() {
            "function_call" => self.emit_function_call(item, pending),
            "reasoning" => Self::emit_reasoning(item, pending),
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
            .and_then(|e| e.message)
            .unwrap_or_else(|| "OpenAI response failed".into());
        pending.push_back(Err(ClientError::StreamParse(msg)));
    }

    fn handle_error(
        error: Option<ResponsesErrorDetail>,
        message: Option<String>,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let msg = error
            .and_then(|e| e.message)
            .or(message)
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
struct ResponsesRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<ResponsesInputItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponsesTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoning>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<&'static str>,
    store: bool,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct ResponsesReasoning {
    effort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

impl ResponsesRequest {
    fn from_request(req: &Request) -> Result<Self, ClientError> {
        let mut input = Vec::new();
        for msg in &req.messages {
            push_message_items(msg, &mut input)?;
        }

        let tools = req.tools.iter().map(ResponsesTool::from_spec).collect();
        let reasoning = req.reasoning_effort.map(|effort| {
            let effort = match effort {
                ReasoningEffort::Off => {
                    return ResponsesReasoning {
                        effort: "none",
                        summary: None,
                    };
                }
                ReasoningEffort::Minimal => "minimal",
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

        Ok(Self {
            model: req.model.clone(),
            instructions: req.system.clone(),
            input,
            tools,
            max_output_tokens: req.max_output_tokens,
            reasoning,
            include,
            store: false,
            stream: true,
        })
    }
}

fn push_message_items(msg: &Message, out: &mut Vec<ResponsesInputItem>) -> Result<(), ClientError> {
    let role = match msg.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };

    let has_attachment = msg
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Attachment { .. }));
    let mut parts: Vec<ResponsesContentPart> = Vec::new();

    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                if has_attachment {
                    parts.push(ResponsesContentPart::Text { text: text.clone() });
                } else {
                    out.push(ResponsesInputItem::Message {
                        role,
                        content: ResponsesMessageContent::Text(text.clone()),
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

            ContentBlock::Reasoning { .. } => {}

            ContentBlock::RedactedReasoning { data } => {
                flush_parts(role, &mut parts, out);
                out.push(ResponsesInputItem::Reasoning {
                    summary: Vec::new(),
                    encrypted_content: data.clone(),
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
                    call_id: id.clone(),
                    name: name.clone(),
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
                    call_id: call_id.clone(),
                    output: content.clone(),
                });
            }
        }
    }

    flush_parts(role, &mut parts, out);

    Ok(())
}

fn flush_parts(
    role: &'static str,
    parts: &mut Vec<ResponsesContentPart>,
    out: &mut Vec<ResponsesInputItem>,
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
enum ResponsesInputItem {
    Message {
        role: &'static str,
        content: ResponsesMessageContent,
    },
    Reasoning {
        summary: Vec<Value>,
        encrypted_content: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
        status: &'static str,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponsesMessageContent {
    Text(String),
    Parts(Vec<ResponsesContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ResponsesContentPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image { image_url: String },
    #[serde(rename = "input_file")]
    File { filename: String, file_data: String },
}

impl ResponsesContentPart {
    fn from_attachment(
        media_type: &str,
        filename: Option<&str>,
        source: &AttachmentSource,
    ) -> Result<Self, ClientError> {
        let AttachmentSource::Base64 { data } = source else {
            return Err(ClientError::UnsupportedContent(
                "unresolved blob_ref attachment cannot be serialized on the OpenAI wire".into(),
            ));
        };
        let Some(normalized) = normalize_media_type(media_type) else {
            return Err(ClientError::UnsupportedContent(format!(
                "unsupported attachment media type `{media_type}` on the OpenAI wire"
            )));
        };
        if normalized.starts_with("image/") {
            Ok(Self::Image {
                image_url: format!("data:{normalized};base64,{data}"),
            })
        } else if normalized == "application/pdf" {
            Ok(Self::File {
                filename: filename.unwrap_or("attachment.pdf").to_owned(),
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
struct ResponsesTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
}

impl ResponsesTool {
    fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            kind: "function",
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.input_schema.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesStreamEvent {
    #[serde(rename = "type")]
    kind: String,
    delta: Option<String>,
    item: Option<ResponsesOutputItem>,
    response: Option<ResponsesCompletedBody>,
    error: Option<ResponsesErrorDetail>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesOutputItem {
    #[serde(rename = "type")]
    kind: String,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    encrypted_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesCompletedBody {
    usage: Option<ResponsesUsage>,
    incomplete_details: Option<ResponsesIncompleteDetails>,
    error: Option<ResponsesErrorDetail>,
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
struct ResponsesErrorDetail {
    message: Option<String>,
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;
    use indoc::indoc;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::ProviderWire;
    use crate::test_support::test_provider_config;

    fn test_config(base_url: String) -> ProviderConfig {
        ProviderConfig {
            base_url: Some(base_url),
            api_key: Some("test-openai-key".into()),
            no_proxy: true,
            ..test_provider_config(ProviderWire::OpenAi)
        }
    }

    #[tokio::test]
    async fn streams_reasoning_text_tool_call_and_usage() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            event: response.reasoning_summary_text.delta
            data: {"type":"response.reasoning_summary_text.delta","delta":"Thinking..."}

            event: response.output_item.done
            data: {"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"enc-blob-123"}}

            event: response.output_text.delta
            data: {"type":"response.output_text.delta","delta":"Hello "}

            event: response.output_text.delta
            data: {"type":"response.output_text.delta","delta":"world!"}

            event: response.output_item.done
            data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_42","name":"read_file","arguments":"{\"path\":\"README.md\"}"}}

            event: response.completed
            data: {"type":"response.completed","response":{"usage":{"input_tokens":15,"output_tokens":9,"input_tokens_details":{"cached_tokens":10},"output_tokens_details":{"reasoning_tokens":3}}}}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer test-openai-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let wire = OpenAiWire::new(test_config(format!("{}/v1/", server.uri()))).unwrap();

        let req = Request {
            model: "gpt-6.2".into(),
            system: Some("You are concise.".into()),
            messages: vec![Message::user("Hi")],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
                deferred: false,
            }],
            max_output_tokens: Some(256),
            reasoning_effort: Some(ReasoningEffort::High),
        };

        let mut stream = wire.stream(req).await.unwrap();
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }

        assert_eq!(
            events,
            vec![
                ResponseEvent::ReasoningDelta {
                    text: "Thinking...".into(),
                    signature: None,
                },
                ResponseEvent::RedactedReasoning("enc-blob-123".into()),
                ResponseEvent::TextDelta("Hello ".into()),
                ResponseEvent::TextDelta("world!".into()),
                ResponseEvent::ToolCall {
                    id: "call_42".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "README.md"}),
                    thought_signature: None,
                },
                ResponseEvent::Usage(Usage {
                    input_tokens: 5,
                    output_tokens: 9,
                    reasoning_tokens: 3,
                    cache_read_tokens: 10,
                    cache_write_tokens: 0,
                }),
                ResponseEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[tokio::test]
    async fn extra_headers_authorization_takes_precedence_over_api_key() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            event: response.completed
            data: {"type":"response.completed","response":{}}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer custom-extra-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let mut cfg = test_config(format!("{}/v1", server.uri()));
        cfg.extra_headers
            .insert("Authorization".into(), "Bearer custom-extra-token".into());

        let wire = OpenAiWire::new(cfg).unwrap();
        let req = Request {
            model: "gpt-6.2".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };

        let mut stream = wire.stream(req).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }

    #[tokio::test]
    async fn http_error_status_returns_client_error() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;

        let wire = OpenAiWire::new(test_config(format!("{}/v1", server.uri()))).unwrap();
        let req = Request {
            model: "gpt-6.2".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };

        let Err(err) = wire.stream(req).await else {
            panic!("401 response must fail");
        };
        assert!(matches!(
            err,
            ClientError::HttpStatus { status: 401, ref body } if body == "unauthorized"
        ));
    }

    #[tokio::test]
    async fn sse_buffer_handles_split_utf8_across_chunks() {
        let line = indoc! {r#"
            data: {"type":"response.output_text.delta","delta":"你好"}

        "#};
        let bytes = line.as_bytes();
        // Split right in the middle of the multi-byte UTF-8 character '你'.
        let split_at = line.find('你').unwrap() + 1;

        let events: Vec<_> = parse_sse_stream(futures_util::stream::iter([
            Ok::<_, ClientError>(bytes[..split_at].to_vec()),
            Ok(bytes[split_at..].to_vec()),
        ]))
        .collect()
        .await;

        assert_eq!(
            events.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            vec![ResponseEvent::TextDelta("你好".into())]
        );
    }

    #[tokio::test]
    async fn function_call_missing_call_id_or_name_returns_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"response.output_item.done","item":{"type":"function_call","name":"read_file","arguments":"{}"}}

            data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"","name":"read_file","arguments":"{}"}}

            data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"","arguments":"{}"}}

        "#};

        let events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            OpenAiSseParser::default(),
        )
        .await;

        assert_eq!(events.len(), 3);
        for item in events {
            assert!(matches!(item, Err(ClientError::StreamParse(_))));
        }
    }

    #[tokio::test]
    async fn max_output_tokens_stop_reason() {
        let chunk = indoc! {r#"
            data: {"type":"response.completed","response":{"incomplete_details":{"reason":"max_output_tokens"}}}

        "#};

        let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            OpenAiSseParser::default(),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
        assert_eq!(events, vec![ResponseEvent::Done(StopReason::MaxTokens)]);
    }

    #[tokio::test]
    async fn response_incomplete_maps_stop_reasons_unconditionally() {
        let cases = [
            (
                indoc! {r#"
                    data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}

                "#},
                StopReason::MaxTokens,
            ),
            (
                indoc! {r#"
                    data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}

                "#},
                StopReason::Other("content_filter".into()),
            ),
            (
                indoc! {r#"
                    data: {"type":"response.incomplete","response":{}}

                "#},
                StopReason::Other("incomplete".into()),
            ),
        ];

        for (chunk, expected) in cases {
            let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
                vec![chunk.as_bytes().to_vec()],
                OpenAiSseParser {
                    saw_tool_call: true,
                },
            )
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
            assert_eq!(events, vec![ResponseEvent::Done(expected)]);
        }
    }

    #[tokio::test]
    async fn response_failed_and_error_events_return_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"response.failed","response":{"error":{"message":"rate limit exceeded"}}}

            data: {"type":"error","error":{"message":"internal error"}}

        "#};

        let mut events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            OpenAiSseParser::default(),
        )
        .await;

        let err1 = events.remove(0).unwrap_err();
        assert!(matches!(err1, ClientError::StreamParse(ref msg) if msg == "rate limit exceeded"));

        let err2 = events.remove(0).unwrap_err();
        assert!(matches!(err2, ClientError::StreamParse(ref msg) if msg == "internal error"));
    }

    #[test]
    fn tool_result_round_trip_request_serialization() {
        let req = Request {
            model: "gpt-6.2".into(),
            system: Some("Use tools when needed.".into()),
            messages: vec![
                Message::user("Read Cargo.toml"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::RedactedReasoning {
                            data: "enc-replay-blob".into(),
                        },
                        ContentBlock::ToolCall {
                            id: "call_99".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "Cargo.toml"}),
                            thought_signature: None,
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        call_id: "call_99".into(),
                        content: "[workspace]".into(),
                        is_error: false,
                    }],
                },
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
                deferred: false,
            }],
            max_output_tokens: Some(512),
            reasoning_effort: Some(ReasoningEffort::Max),
        };

        let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(encoded["model"], "gpt-6.2");
        assert_eq!(encoded["instructions"], "Use tools when needed.");
        assert_eq!(encoded["max_output_tokens"], 512);
        assert_eq!(encoded["reasoning"]["effort"], "max");
        assert_eq!(encoded["reasoning"]["summary"], "auto");
        assert_eq!(encoded["include"][0], "reasoning.encrypted_content");
        assert_eq!(encoded["store"], false);
        assert_eq!(encoded["stream"], true);
        assert_eq!(encoded["tools"][0]["type"], "function");
        assert_eq!(encoded["tools"][0]["name"], "read_file");

        assert_eq!(encoded["input"][0]["type"], "message");
        assert_eq!(encoded["input"][0]["role"], "user");
        assert_eq!(encoded["input"][0]["content"], "Read Cargo.toml");

        assert_eq!(encoded["input"][1]["type"], "reasoning");
        assert_eq!(encoded["input"][1]["summary"], serde_json::json!([]));
        assert_eq!(encoded["input"][1]["encrypted_content"], "enc-replay-blob");

        assert_eq!(encoded["input"][2]["type"], "function_call");
        assert_eq!(encoded["input"][2]["call_id"], "call_99");
        assert_eq!(encoded["input"][2]["name"], "read_file");
        assert_eq!(encoded["input"][2]["arguments"], r#"{"path":"Cargo.toml"}"#);
        assert_eq!(encoded["input"][2]["status"], "completed");

        assert_eq!(encoded["input"][3]["type"], "function_call_output");
        assert_eq!(encoded["input"][3]["call_id"], "call_99");
        assert_eq!(encoded["input"][3]["output"], "[workspace]");

        let mut off_req = req;
        off_req.reasoning_effort = Some(ReasoningEffort::Off);
        let off_encoded =
            serde_json::to_value(ResponsesRequest::from_request(&off_req).unwrap()).unwrap();
        assert_eq!(off_encoded["reasoning"]["effort"], "none");
        assert!(off_encoded["reasoning"].get("summary").is_none());
        assert!(off_encoded.get("include").is_none());
    }

    #[test]
    fn serializes_supported_attachments_and_rejects_invalid_ones() {
        let req = Request {
            model: "gpt-6.2-astra".into(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "Inspect these".into(),
                    },
                    ContentBlock::Attachment {
                        media_type: "Image/PNG".into(),
                        filename: None,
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
                    ContentBlock::Attachment {
                        media_type: "application/pdf".into(),
                        filename: None,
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

        let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(encoded["input"][0]["type"], "message");
        assert_eq!(encoded["input"][0]["role"], "user");
        let content = &encoded["input"][0]["content"];
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "Inspect these");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/png;base64,aGVsbG8=");
        assert_eq!(content[2]["type"], "input_file");
        assert_eq!(content[2]["filename"], "spec.pdf");
        assert_eq!(content[2]["file_data"], "data:application/pdf;base64,AAAA");
        assert_eq!(content[3]["type"], "input_file");
        assert_eq!(content[3]["filename"], "attachment.pdf");
        assert_eq!(content[3]["file_data"], "data:application/pdf;base64,AAAA");

        let blob_ref_req = Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: None,
                    source: AttachmentSource::BlobRef {
                        sha256: "abc123".into(),
                        size_bytes: 5,
                    },
                }],
            }],
            ..req.clone()
        };
        let err = ResponsesRequest::from_request(&blob_ref_req).unwrap_err();
        assert!(matches!(err, ClientError::UnsupportedContent(_)));

        let unsupported_mime_req = Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Attachment {
                    media_type: "audio/mp3".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".into(),
                    },
                }],
            }],
            ..req.clone()
        };
        let err = ResponsesRequest::from_request(&unsupported_mime_req).unwrap_err();
        assert!(matches!(err, ClientError::UnsupportedContent(_)));

        let empty_subtype_req = Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Attachment {
                    media_type: "image/".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".into(),
                    },
                }],
            }],
            ..req
        };
        let err = ResponsesRequest::from_request(&empty_subtype_req).unwrap_err();
        assert!(matches!(err, ClientError::UnsupportedContent(_)));
    }

    #[test]
    fn flushes_attachment_parts_around_non_message_blocks() {
        let req = Request {
            model: "gpt-6.2-astra".into(),
            system: None,
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Attachment {
                        media_type: "image/png".into(),
                        filename: None,
                        source: AttachmentSource::Base64 {
                            data: "aGVsbG8=".into(),
                        },
                    },
                    ContentBlock::RedactedReasoning {
                        data: "enc-mid".into(),
                    },
                    ContentBlock::Text {
                        text: "After reasoning".into(),
                    },
                    ContentBlock::ToolCall {
                        id: "call_mid".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "a.rs"}),
                        thought_signature: None,
                    },
                ],
            }],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };
        let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(encoded["input"][0]["type"], "message");
        assert_eq!(encoded["input"][0]["content"][0]["type"], "input_image");
        assert_eq!(encoded["input"][1]["type"], "reasoning");
        assert_eq!(encoded["input"][2]["type"], "message");
        assert_eq!(encoded["input"][2]["content"][0]["type"], "input_text");
        assert_eq!(encoded["input"][3]["type"], "function_call");
    }
}
