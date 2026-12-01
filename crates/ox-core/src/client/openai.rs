//! `OpenAI` Responses API streaming wire implementation.

use std::collections::VecDeque;

use async_trait::async_trait;
use futures_util::{StreamExt as _, stream};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{
    ClientError, EventStream, MAX_SSE_LINE_BYTES, ReasoningEffort, Request, ResponseEvent,
    StopReason, Usage, Wire, build_http_client, has_extra_header, send_with_retry,
};
use crate::config::ProviderConfig;
use crate::message::{ContentBlock, Message, Role, ToolSpec};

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

    async fn resolve_credential(&self) -> Result<Option<String>, ClientError> {
        if let Some(key) = self.config.resolve_api_key().await? {
            return Ok(Some(key));
        }

        if let Ok(env_key) = std::env::var("OPENAI_API_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        Ok(None)
    }
}

#[async_trait]
impl Wire for OpenAiWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint();
        let body = ResponsesRequest::from_request(&req);

        let has_auth_header = has_extra_header(&self.config, "authorization");

        let auth_header = if !has_auth_header
            && let Some(credential) = self.resolve_credential().await?
        {
            let value = HeaderValue::from_str(&format!("Bearer {credential}")).map_err(|err| {
                ClientError::InvalidHeader {
                    name: AUTHORIZATION.to_string(),
                    message: err.to_string(),
                }
            })?;
            Some(value)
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

        let byte_stream = response.bytes_stream();
        let state = SseStreamState {
            byte_stream,
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            saw_tool_call: false,
        };

        let event_stream = stream::unfold(state, |mut state| async move {
            loop {
                if let Some(item) = state.pending.pop_front() {
                    return Some((item, state));
                }

                if state.finished {
                    return None;
                }

                match state.byte_stream.next().await {
                    Some(Ok(chunk)) => {
                        state.buffer.extend_from_slice(&chunk);
                        state.drain_complete_lines();
                    }

                    Some(Err(err)) => {
                        state.finished = true;
                        return Some((Err(ClientError::Http(err)), state));
                    }

                    None => {
                        state.finished = true;
                        state.flush_remaining();
                    }
                }
            }
        });

        Ok(Box::pin(event_stream))
    }
}

struct SseStreamState<S> {
    byte_stream: S,
    buffer: Vec<u8>,
    pending: VecDeque<Result<ResponseEvent, ClientError>>,
    finished: bool,
    saw_tool_call: bool,
}

impl<S> SseStreamState<S> {
    fn drain_complete_lines(&mut self) {
        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            if pos > MAX_SSE_LINE_BYTES {
                self.buffer.clear();
                self.finished = true;
                self.pending.push_back(Err(ClientError::StreamParse(format!(
                    "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
                ))));
                return;
            }
            let mut line_bytes: Vec<u8> = self.buffer.drain(..=pos).collect();
            line_bytes.pop(); // remove '\n'
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            self.process_line(&line_bytes);
        }
        if self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.buffer.clear();
            self.finished = true;
            self.pending.push_back(Err(ClientError::StreamParse(format!(
                "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
            ))));
        }
    }

    fn flush_remaining(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let mut line_bytes = std::mem::take(&mut self.buffer);
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        self.process_line(&line_bytes);
    }

    fn process_line(&mut self, line_bytes: &[u8]) {
        if line_bytes.is_empty() {
            return;
        }
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            self.pending.push_back(Err(ClientError::StreamParse(
                "invalid UTF-8 in SSE line".into(),
            )));
            return;
        };

        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }

        match serde_json::from_str::<ResponsesStreamEvent>(payload) {
            Ok(event) => self.emit_event(event),

            Err(err) => self.pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse OpenAI SSE event: {err}"
            )))),
        }
    }

    fn emit_event(&mut self, event: ResponsesStreamEvent) {
        match event.kind.as_str() {
            "response.output_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    self.pending.push_back(Ok(ResponseEvent::TextDelta(delta)));
                }
            }

            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    self.pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                        text: delta,
                        signature: None,
                    }));
                }
            }

            "response.output_item.done" => {
                if let Some(item) = event.item {
                    match item.kind.as_str() {
                        "function_call" => self.emit_function_call(item),

                        "reasoning" => {
                            if let Some(data) = item.encrypted_content
                                && !data.is_empty()
                            {
                                self.pending
                                    .push_back(Ok(ResponseEvent::RedactedReasoning(data)));
                            }
                        }

                        _ => {}
                    }
                }
            }

            "response.completed" => {
                let mut stop_reason = if self.saw_tool_call {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };

                if let Some(resp) = event.response {
                    self.emit_usage(resp.usage);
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

                self.pending.push_back(Ok(ResponseEvent::Done(stop_reason)));
            }

            "response.incomplete" => {
                let reason = event
                    .response
                    .as_ref()
                    .and_then(|r| r.incomplete_details.as_ref())
                    .and_then(|d| d.reason.as_deref());
                let stop_reason = match reason {
                    Some("max_output_tokens") => StopReason::MaxTokens,
                    Some(other) => StopReason::Other(other.to_owned()),
                    None => StopReason::Other("incomplete".into()),
                };

                self.emit_usage(event.response.and_then(|r| r.usage));
                self.pending.push_back(Ok(ResponseEvent::Done(stop_reason)));
            }

            "response.failed" => {
                let msg = event
                    .response
                    .and_then(|r| r.error)
                    .and_then(|e| e.message)
                    .unwrap_or_else(|| "OpenAI response failed".into());
                self.pending.push_back(Err(ClientError::StreamParse(msg)));
            }

            "error" => {
                let msg = event
                    .error
                    .and_then(|e| e.message)
                    .or(event.message)
                    .unwrap_or_else(|| "OpenAI stream error".into());
                self.pending.push_back(Err(ClientError::StreamParse(msg)));
            }

            _ => {}
        }
    }

    fn emit_function_call(&mut self, item: ResponsesOutputItem) {
        let Some(id) = item.call_id.filter(|s| !s.is_empty()) else {
            self.pending.push_back(Err(ClientError::StreamParse(
                "function_call item missing non-empty call_id".into(),
            )));
            return;
        };
        let Some(name) = item.name.filter(|s| !s.is_empty()) else {
            self.pending.push_back(Err(ClientError::StreamParse(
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
                    self.pending.push_back(Err(ClientError::StreamParse(format!(
                        "failed to parse function_call arguments: {err}"
                    ))));
                    return;
                }
            }
        };
        self.pending.push_back(Ok(ResponseEvent::ToolCall {
            id,
            name,
            arguments,
            thought_signature: None,
        }));
    }

    fn emit_usage(&mut self, usage: Option<ResponsesUsage>) {
        if let Some(usage) = usage {
            let cache_read_tokens = usage
                .input_tokens_details
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0);
            self.pending.push_back(Ok(ResponseEvent::Usage(Usage {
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
    fn from_request(req: &Request) -> Self {
        let mut input = Vec::new();
        for msg in &req.messages {
            push_message_items(msg, &mut input);
        }

        let tools = req.tools.iter().map(ResponsesTool::from_spec).collect();
        let reasoning = req.reasoning_effort.map(|effort| match effort {
            ReasoningEffort::Off => ResponsesReasoning {
                effort: "none",
                summary: None,
            },

            other => ResponsesReasoning {
                effort: match other {
                    ReasoningEffort::Minimal => "minimal",
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                    ReasoningEffort::Xhigh => "xhigh",
                    ReasoningEffort::Max => "max",
                    ReasoningEffort::Off => unreachable!(),
                },
                summary: Some("auto"),
            },
        });
        let include = match req.reasoning_effort {
            Some(effort) if effort != ReasoningEffort::Off => {
                vec!["reasoning.encrypted_content"]
            }

            _ => Vec::new(),
        };

        Self {
            model: req.model.clone(),
            instructions: req.system.clone(),
            input,
            tools,
            max_output_tokens: req.max_output_tokens,
            reasoning,
            include,
            store: false,
            stream: true,
        }
    }
}

fn push_message_items(msg: &Message, out: &mut Vec<ResponsesInputItem>) {
    let role = match msg.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };

    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                out.push(ResponsesInputItem::Message {
                    role,
                    content: text.clone(),
                });
            }

            ContentBlock::Reasoning { .. } => {}

            ContentBlock::RedactedReasoning { data } => {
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
                out.push(ResponsesInputItem::FunctionCallOutput {
                    call_id: call_id.clone(),
                    output: content.clone(),
                });
            }
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesInputItem {
    Message {
        role: &'static str,
        content: String,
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
    use std::collections::BTreeMap;

    use indoc::indoc;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::ProviderWire;

    fn test_config(base_url: String) -> ProviderConfig {
        ProviderConfig {
            wire: ProviderWire::OpenAi,
            base_url: Some(base_url),
            api_key: Some("test-openai-key".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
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
            }],
            max_output_tokens: Some(512),
            reasoning_effort: Some(ReasoningEffort::Max),
        };

        let encoded = serde_json::to_value(ResponsesRequest::from_request(&req)).unwrap();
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
        let off_encoded = serde_json::to_value(ResponsesRequest::from_request(&off_req)).unwrap();
        assert_eq!(off_encoded["reasoning"]["effort"], "none");
        assert!(off_encoded["reasoning"].get("summary").is_none());
        assert!(off_encoded.get("include").is_none());
    }

    #[test]
    fn sse_buffer_handles_split_utf8_across_chunks() {
        let line = indoc! {r#"
            data: {"type":"response.output_text.delta","delta":"你好"}
        "#};
        let bytes = line.as_bytes();
        // Split right in the middle of the multi-byte UTF-8 character '你'.
        let split_at = line.find('你').unwrap() + 1;

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(&bytes[..split_at]);
        state.drain_complete_lines();
        assert!(state.pending.is_empty());

        state.buffer.extend_from_slice(&bytes[split_at..]);
        state.drain_complete_lines();
        assert_eq!(
            state.pending.pop_front().unwrap().unwrap(),
            ResponseEvent::TextDelta("你好".into())
        );
    }

    #[test]
    fn max_output_tokens_stop_reason() {
        let chunk = indoc! {r#"
            data: {"type":"response.completed","response":{"incomplete_details":{"reason":"max_output_tokens"}}}
        "#};

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(chunk.as_bytes());
        state.drain_complete_lines();

        let events: Vec<ResponseEvent> = state.pending.into_iter().map(Result::unwrap).collect();
        assert_eq!(events, vec![ResponseEvent::Done(StopReason::MaxTokens)]);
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

    #[test]
    fn response_failed_and_error_events_return_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"response.failed","response":{"error":{"message":"rate limit exceeded"}}}
            data: {"type":"error","error":{"message":"internal error"}}
        "#};

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(chunk.as_bytes());
        state.drain_complete_lines();

        let err1 = state.pending.pop_front().unwrap().unwrap_err();
        assert!(matches!(err1, ClientError::StreamParse(ref msg) if msg == "rate limit exceeded"));

        let err2 = state.pending.pop_front().unwrap().unwrap_err();
        assert!(matches!(err2, ClientError::StreamParse(ref msg) if msg == "internal error"));
    }

    #[test]
    fn response_incomplete_maps_stop_reasons_unconditionally() {
        let cases = [
            (
                r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
                StopReason::MaxTokens,
            ),
            (
                r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
                StopReason::Other("content_filter".into()),
            ),
            (
                r#"data: {"type":"response.incomplete","response":{}}"#,
                StopReason::Other("incomplete".into()),
            ),
        ];

        for (line, expected) in cases {
            let mut state = SseStreamState {
                byte_stream: (),
                buffer: Vec::new(),
                pending: VecDeque::new(),
                finished: false,
                saw_tool_call: true,
            };
            state.buffer.extend_from_slice(line.as_bytes());
            state.buffer.push(b'\n');
            state.drain_complete_lines();

            let events: Vec<ResponseEvent> =
                state.pending.into_iter().map(Result::unwrap).collect();
            assert_eq!(events, vec![ResponseEvent::Done(expected)]);
        }
    }

    #[test]
    fn function_call_missing_call_id_or_name_returns_stream_parse_error() {
        let chunk = indoc! {r#"
            data: {"type":"response.output_item.done","item":{"type":"function_call","name":"read_file","arguments":"{}"}}
            data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"","name":"read_file","arguments":"{}"}}
            data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"","arguments":"{}"}}
        "#};

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(chunk.as_bytes());
        state.drain_complete_lines();

        assert_eq!(state.pending.len(), 3);
        for item in state.pending {
            assert!(matches!(item, Err(ClientError::StreamParse(_))));
        }
        assert!(!state.saw_tool_call);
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
}
