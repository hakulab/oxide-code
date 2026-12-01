//! Native Google Gemini streaming wire implementation.

use std::collections::{HashMap, VecDeque};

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

/// Default base URL for the Google Gemini API.
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Authentication header style used by [`GoogleWire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleAuthStyle {
    /// Send the resolved credential in the `x-goog-api-key` header.
    ApiKeyHeader,
    /// Send the resolved credential as `Authorization: Bearer <token>`.
    Bearer,
}

/// Streaming client for the native Google Gemini API.
#[derive(Debug, Clone)]
pub struct GoogleWire {
    http: reqwest::Client,
    config: ProviderConfig,
    auth_style: GoogleAuthStyle,
}

impl GoogleWire {
    /// Creates a new [`GoogleWire`] from a [`ProviderConfig`].
    ///
    /// Uses `Authorization: Bearer` when `auth_command` is configured without a static API key,
    /// and `x-goog-api-key` otherwise.
    pub fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        let http = build_http_client(&config)?;
        let has_inline_key = config
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let auth_style =
            if !has_inline_key && config.api_key_file.is_none() && config.auth_command.is_some() {
                GoogleAuthStyle::Bearer
            } else {
                GoogleAuthStyle::ApiKeyHeader
            };
        Ok(Self {
            http,
            config,
            auth_style,
        })
    }

    /// Overrides the authentication header style.
    #[must_use]
    pub fn with_auth_style(mut self, auth_style: GoogleAuthStyle) -> Self {
        self.auth_style = auth_style;
        self
    }

    fn endpoint(&self, model: &str) -> String {
        let base = self
            .config
            .base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        format!("{base}/models/{model}:streamGenerateContent?alt=sse")
    }

    async fn resolve_credential(&self) -> Result<Option<String>, ClientError> {
        if let Some(key) = self.config.resolve_api_key().await? {
            return Ok(Some(key));
        }

        if let Ok(env_key) = std::env::var("GEMINI_API_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        Ok(None)
    }
}

#[async_trait]
impl Wire for GoogleWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint(&req.model);
        let body = GeminiRequest::from_request(&req);

        let has_auth_header = has_extra_header(&self.config, "authorization")
            || has_extra_header(&self.config, "x-goog-api-key");

        let auth_header =
            if !has_auth_header && let Some(credential) = self.resolve_credential().await? {
                match self.auth_style {
                    GoogleAuthStyle::ApiKeyHeader => {
                        let value = HeaderValue::from_str(&credential).map_err(|err| {
                            ClientError::InvalidHeader {
                                name: "x-goog-api-key".into(),
                                message: err.to_string(),
                            }
                        })?;
                        Some(("x-goog-api-key", value))
                    }

                    GoogleAuthStyle::Bearer => {
                        let value = HeaderValue::from_str(&format!("Bearer {credential}"))
                            .map_err(|err| ClientError::InvalidHeader {
                                name: AUTHORIZATION.to_string(),
                                message: err.to_string(),
                            })?;
                        Some((AUTHORIZATION.as_str(), value))
                    }
                }
            } else {
                None
            };

        let response = send_with_retry(&self.config, || {
            let mut request = self.http.post(&url).json(&body);
            if let Some((name, value)) = &auth_header {
                request = request.header(*name, value.clone());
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
            call_counter: 0,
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
    call_counter: u64,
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

        match serde_json::from_str::<GeminiChunk>(payload) {
            Ok(chunk) => self.emit_chunk(chunk),

            Err(err) => self.pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse Gemini SSE chunk: {err}"
            )))),
        }
    }

    fn emit_chunk(&mut self, chunk: GeminiChunk) {
        let mut finish_reasons = Vec::new();

        for candidate in chunk.candidates.unwrap_or_default() {
            if let Some(content) = candidate.content {
                for part in content.parts.unwrap_or_default() {
                    if let Some(call) = part.function_call {
                        self.saw_tool_call = true;
                        let id = call.id.unwrap_or_else(|| {
                            self.call_counter += 1;
                            format!("call_{}", self.call_counter)
                        });
                        self.pending.push_back(Ok(ResponseEvent::ToolCall {
                            id,
                            name: call.name,
                            arguments: call
                                .args
                                .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
                            thought_signature: part.thought_signature,
                        }));
                    } else if part.thought.unwrap_or(false)
                        || (part.text.is_none() && part.thought_signature.is_some())
                    {
                        let text = part.text.unwrap_or_default();
                        if !text.is_empty() || part.thought_signature.is_some() {
                            self.pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                                text,
                                signature: part.thought_signature,
                            }));
                        }
                    } else if let Some(text) = part.text
                        && !text.is_empty()
                    {
                        self.pending.push_back(Ok(ResponseEvent::TextDelta(text)));
                    }
                }
            }

            if let Some(reason) = candidate.finish_reason {
                finish_reasons.push(reason);
            }
        }

        if let Some(usage) = chunk.usage_metadata {
            let cache_read_tokens = usage.cached_content.unwrap_or(0);
            self.pending.push_back(Ok(ResponseEvent::Usage(Usage {
                input_tokens: usage.prompt.unwrap_or(0).saturating_sub(cache_read_tokens),
                output_tokens: usage.candidates.unwrap_or(0),
                reasoning_tokens: usage.thoughts.unwrap_or(0),
                cache_read_tokens,
                cache_write_tokens: 0,
            })));
        }

        for reason in finish_reasons {
            let stop = match reason.as_str() {
                "STOP" if self.saw_tool_call => StopReason::ToolUse,
                "STOP" => StopReason::EndTurn,
                "MAX_TOKENS" => StopReason::MaxTokens,
                other => StopReason::Other(other.to_owned()),
            };
            self.pending.push_back(Ok(ResponseEvent::Done(stop)));
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<GeminiTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
}

impl GeminiRequest {
    fn from_request(req: &Request) -> Self {
        let mut call_names: HashMap<&str, &str> = HashMap::new();
        for msg in &req.messages {
            for block in &msg.content {
                if let ContentBlock::ToolCall { id, name, .. } = block {
                    call_names.insert(id.as_str(), name.as_str());
                }
            }
        }

        let system_instruction = req.system.as_ref().map(|text| GeminiContent {
            role: None,
            parts: vec![GeminiPart::text(text.clone())],
        });

        let contents = req
            .messages
            .iter()
            .map(|msg| GeminiContent::from_message(msg, &call_names))
            .filter(|content| !content.parts.is_empty())
            .collect();

        let tools = if req.tools.is_empty() {
            Vec::new()
        } else {
            vec![GeminiTool {
                function_declarations: req
                    .tools
                    .iter()
                    .map(GeminiFunctionDeclaration::from_spec)
                    .collect(),
            }]
        };

        let thinking_config = req.reasoning_effort.map(|effort| match effort {
            ReasoningEffort::Off => GeminiThinkingConfig {
                thinking_level: None,
                thinking_budget: Some(0),
                include_thoughts: None,
            },

            other => GeminiThinkingConfig {
                thinking_level: Some(match other {
                    ReasoningEffort::Minimal => "MINIMAL",
                    ReasoningEffort::Low => "LOW",
                    ReasoningEffort::Medium => "MEDIUM",
                    ReasoningEffort::High => "HIGH",
                    ReasoningEffort::Xhigh | ReasoningEffort::Max => "XHIGH",
                    ReasoningEffort::Off => unreachable!(),
                }),
                thinking_budget: None,
                include_thoughts: Some(true),
            },
        });
        let generation_config = if req.max_output_tokens.is_some() || thinking_config.is_some() {
            Some(GeminiGenerationConfig {
                max_output_tokens: req.max_output_tokens,
                thinking_config,
            })
        } else {
            None
        };

        Self {
            system_instruction,
            contents,
            tools,
            generation_config,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    parts: Vec<GeminiPart>,
}

impl GeminiContent {
    fn from_message(msg: &Message, call_names: &HashMap<&str, &str>) -> Self {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "model",
        };
        let parts = msg
            .content
            .iter()
            .filter_map(|block| GeminiPart::from_block(block, call_names))
            .collect();
        Self {
            role: Some(role),
            parts,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCallOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponseOut>,
}

impl GeminiPart {
    fn text(text: String) -> Self {
        Self {
            text: Some(text),
            thought: None,
            thought_signature: None,
            function_call: None,
            function_response: None,
        }
    }

    fn from_block(block: &ContentBlock, call_names: &HashMap<&str, &str>) -> Option<Self> {
        match block {
            ContentBlock::Text { text } => Some(Self::text(text.clone())),

            ContentBlock::Reasoning { text, signature } => Some(Self {
                text: Some(text.clone()),
                thought: Some(true),
                thought_signature: signature.clone(),
                function_call: None,
                function_response: None,
            }),

            ContentBlock::RedactedReasoning { .. } => None,

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            } => Some(Self {
                text: None,
                thought: None,
                thought_signature: thought_signature.clone(),
                function_call: Some(GeminiFunctionCallOut {
                    id: Some(id.clone()),
                    name: name.clone(),
                    args: arguments.clone(),
                }),
                function_response: None,
            }),

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => {
                let name = call_names
                    .get(call_id.as_str())
                    .copied()
                    .unwrap_or(call_id.as_str())
                    .to_owned();
                let response = if *is_error {
                    serde_json::json!({ "error": content })
                } else {
                    serde_json::json!({ "output": content })
                };
                Some(Self {
                    text: None,
                    thought: None,
                    thought_signature: None,
                    function_call: None,
                    function_response: Some(GeminiFunctionResponseOut {
                        id: Some(call_id.clone()),
                        name,
                        response,
                    }),
                })
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct GeminiFunctionCallOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    args: Value,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionResponseOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    response: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiTool {
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    parameters: Value,
}

impl GeminiFunctionDeclaration {
    fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.input_schema.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<GeminiThinkingConfig>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_thoughts: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiChunk {
    candidates: Option<Vec<GeminiCandidate>>,
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: Option<GeminiResponseContent>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiResponseContent {
    parts: Option<Vec<GeminiResponsePart>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponsePart {
    text: Option<String>,
    thought: Option<bool>,
    thought_signature: Option<String>,
    function_call: Option<GeminiFunctionCallIn>,
}

#[derive(Debug, Deserialize)]
struct GeminiFunctionCallIn {
    id: Option<String>,
    name: String,
    args: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct GeminiUsageMetadata {
    #[serde(rename = "promptTokenCount")]
    prompt: Option<u64>,
    #[serde(rename = "candidatesTokenCount")]
    candidates: Option<u64>,
    #[serde(rename = "thoughtsTokenCount")]
    thoughts: Option<u64>,
    #[serde(rename = "cachedContentTokenCount")]
    cached_content: Option<u64>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indoc::indoc;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::ProviderWire;

    #[tokio::test]
    async fn streams_reasoning_text_tool_call_and_usage() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Thinking...","thought":true,"thoughtSignature":"sig-abc"}]}}]}

            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hello ","thoughtSignature":"sig-text"}]}}]}

            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"world!"},{"functionCall":{"id":"call_42","name":"read_file","args":{"path":"README.md"}},"thoughtSignature":"sig-call-42"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":8,"thoughtsTokenCount":4,"cachedContentTokenCount":6}}

        "#};

        Mock::given(method("POST"))
            .and(path(
                "/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            ))
            .and(query_param("alt", "sse"))
            .and(header("x-goog-api-key", "test-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let wire = GoogleWire::new(ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some(format!("{}/v1beta", server.uri())),
            api_key: Some("test-key".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        })
        .unwrap();

        let req = Request {
            model: "gemini-4-hydrogen".into(),
            system: Some("You are concise.".into()),
            messages: vec![Message::user("Hi")],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            max_output_tokens: Some(256),
            reasoning_effort: Some(ReasoningEffort::Medium),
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
                    signature: Some("sig-abc".into()),
                },
                ResponseEvent::TextDelta("Hello ".into()),
                ResponseEvent::TextDelta("world!".into()),
                ResponseEvent::ToolCall {
                    id: "call_42".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "README.md"}),
                    thought_signature: Some("sig-call-42".into()),
                },
                ResponseEvent::Usage(Usage {
                    input_tokens: 6,
                    output_tokens: 8,
                    reasoning_tokens: 4,
                    cache_read_tokens: 6,
                    cache_write_tokens: 0,
                }),
                ResponseEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[tokio::test]
    async fn supports_bearer_auth_header() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-4-neon:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("authorization", "Bearer dynamic-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let wire = GoogleWire::new(ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some(format!("{}/v1beta", server.uri())),
            api_key: Some("dynamic-token".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        })
        .unwrap()
        .with_auth_style(GoogleAuthStyle::Bearer);

        let req = Request {
            model: "gemini-4-neon".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: None,
        };

        let mut stream = wire.stream(req).await.unwrap();
        let mut texts = Vec::new();
        while let Some(item) = stream.next().await {
            if let ResponseEvent::TextDelta(text) = item.unwrap() {
                texts.push(text);
            }
        }
        assert_eq!(texts, vec!["ok"]);
    }

    #[test]
    fn sse_buffer_handles_split_utf8_across_chunks() {
        let line = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"你好"}]}}]}
        "#};
        let bytes = line.as_bytes();
        // Split right in the middle of the multi-byte UTF-8 character '你'.
        let split_at = line.find('你').unwrap() + 1;

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            call_counter: 0,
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
    fn tool_result_resolves_originating_tool_name() {
        let req = Request {
            model: "gemini-4-hydrogen".into(),
            system: None,
            messages: vec![
                Message::user("Read Cargo.toml"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::RedactedReasoning {
                            data: "ignored-by-google".into(),
                        },
                        ContentBlock::ToolCall {
                            id: "call_99".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "Cargo.toml"}),
                            thought_signature: Some("sig-replay-99".into()),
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
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: Some(ReasoningEffort::High),
        };

        let encoded = serde_json::to_value(GeminiRequest::from_request(&req)).unwrap();
        assert_eq!(
            encoded["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        assert_eq!(
            encoded["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
        assert_eq!(encoded["contents"][1]["parts"].as_array().unwrap().len(), 1);
        assert_eq!(
            encoded["contents"][1]["parts"][0]["thoughtSignature"],
            "sig-replay-99"
        );
        let func_resp = &encoded["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(func_resp["id"], "call_99");
        assert_eq!(func_resp["name"], "read_file");
        assert_eq!(func_resp["response"]["output"], "[workspace]");

        let mut xhigh_req = req.clone();
        xhigh_req.reasoning_effort = Some(ReasoningEffort::Xhigh);
        let xhigh_encoded = serde_json::to_value(GeminiRequest::from_request(&xhigh_req)).unwrap();
        assert_eq!(
            xhigh_encoded["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "XHIGH"
        );

        let mut off_req = req;
        off_req.reasoning_effort = Some(ReasoningEffort::Off);
        let off_encoded = serde_json::to_value(GeminiRequest::from_request(&off_req)).unwrap();
        assert_eq!(
            off_encoded["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );
        assert!(
            off_encoded["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
    }

    #[test]
    fn tool_call_and_finish_reason_in_separate_chunks_yields_tool_use() {
        let chunk1 = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"read_file","args":{"path":"a.rs"}}}]}}]}
        "#};
        let chunk2 = indoc! {r#"
            data: {"candidates":[{"finishReason":"STOP"}]}
        "#};

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            call_counter: 0,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(chunk1.as_bytes());
        state.drain_complete_lines();
        state.buffer.extend_from_slice(chunk2.as_bytes());
        state.drain_complete_lines();

        let events: Vec<ResponseEvent> = state.pending.into_iter().map(Result::unwrap).collect();
        assert_eq!(
            events,
            vec![
                ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[test]
    fn standalone_thought_signature_without_text_emits_reasoning_delta() {
        let chunk = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"thoughtSignature":"sig-only"}]}}]}
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"","thought":true,"thoughtSignature":"sig-empty-text"}]}}]}
        "#};

        let mut state = SseStreamState {
            byte_stream: (),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            call_counter: 0,
            saw_tool_call: false,
        };

        state.buffer.extend_from_slice(chunk.as_bytes());
        state.drain_complete_lines();

        let events: Vec<ResponseEvent> = state.pending.into_iter().map(Result::unwrap).collect();
        assert_eq!(
            events,
            vec![
                ResponseEvent::ReasoningDelta {
                    text: String::new(),
                    signature: Some("sig-only".into()),
                },
                ResponseEvent::ReasoningDelta {
                    text: String::new(),
                    signature: Some("sig-empty-text".into()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn extra_headers_auth_takes_precedence_over_api_key() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

        "#};

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-4-neon:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("authorization", "Bearer custom-header-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer custom-header-token".into());

        let wire = GoogleWire::new(ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some(format!("{}/v1beta", server.uri())),
            api_key: Some("ignored-api-key".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers,
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        })
        .unwrap();

        let req = Request {
            model: "gemini-4-neon".into(),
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

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert!(received[0].headers.get("x-goog-api-key").is_none());
    }
}
