//! Google Gemini native API client implementing [`Wire`].
//!
//! Streams `POST {base_url}/models/{model}:streamGenerateContent?alt=sse`, supporting system
//! instructions, text, thinking (with `thoughtSignature` replay), tool calls, tool results,
//! custom headers, extra CA certificates, and `no_proxy`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::StreamExt as _;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;

use super::{Request, Response, ResponseEvent, StopReason, Wire};
use crate::auth::AuthKind;
use crate::config::ProviderConfig;
use crate::message::{ContentBlock, Message, Replay, Role, WireKind};
use crate::model::TokenUsage;
use crate::tool::ToolDefinition;
use crate::util::tls::{PlatformTrust, Trust};

const STREAM_CHANNEL_CAPACITY: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

// ── Client ──

/// Google Gemini streaming client.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    trust: Arc<dyn Trust>,
    reloads: TaskTracker,
}

impl Client {
    /// Builds a Gemini client from `config` using [`PlatformTrust`] with `config.extra_ca_certs`.
    pub fn from_config(config: &ProviderConfig) -> Result<Self> {
        Self::with_trust(config, PlatformTrust(config.extra_ca_certs.clone()))
    }

    /// Builds a Gemini client from `config` with an explicit [`Trust`] root provider.
    pub fn with_trust(config: &ProviderConfig, trust: impl Trust + 'static) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (name, value) in &config.extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid extra header name {name:?}"))?;
            let header_value = HeaderValue::from_str(value)
                .with_context(|| format!("invalid extra header value for {name:?}"))?;
            headers.insert(header_name, header_value);
        }

        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .default_headers(headers);
        if config.no_proxy {
            builder = builder.no_proxy();
        }
        let http = trust.apply(builder)?.build()?;

        Ok(Self {
            http,
            base_url: config.effective_base_url().trim_end_matches('/').to_owned(),
            trust: Arc::new(trust),
            reloads: TaskTracker::new(),
        })
    }

    fn stream_url(&self, model: &str) -> String {
        format!(
            "{}/models/{model}:streamGenerateContent?alt=sse",
            self.base_url
        )
    }
}

impl Wire for Client {
    fn stream(&self, request: Request<'_>) -> Result<mpsc::Receiver<Result<ResponseEvent>>> {
        let model = request.settings.model().id().to_owned();
        let url = self.stream_url(&model);
        let body = build_request(&request);
        let auth = request.auth.clone();
        let client = self.clone();

        let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        tokio::spawn(async move {
            if let Err(err) = client.run_stream(url, body, auth, model, &tx).await {
                drop(tx.send(Err(err)).await);
            }
        });
        Ok(rx)
    }
}

impl Client {
    async fn run_stream(
        &self,
        url: String,
        body: GenerateContentRequest,
        auth: crate::auth::Auth,
        model: String,
        tx: &mpsc::Sender<Result<ResponseEvent>>,
    ) -> Result<()> {
        let credential = auth.credential(&self.trust, &self.reloads).await?;
        let (header_name, header_value) = match auth.kind() {
            AuthKind::ApiKey => (
                HeaderName::from_static("x-goog-api-key"),
                credential.header().1.clone(),
            ),
            AuthKind::AuthToken | AuthKind::OAuth => (AUTHORIZATION, credential.header().1.clone()),
        };

        let response = self
            .http
            .post(&url)
            .header(header_name, header_value)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("Gemini request failed for {url}"))?;

        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            bail!("Gemini API error ({status}): {body_text}");
        }

        let mut parser = SseParser::new(model);
        let mut byte_stream = response.bytes_stream();

        while let Some(chunk) = byte_stream.next().await {
            let bytes = chunk.context("failed reading Gemini SSE stream")?;
            for event in parser.feed_bytes(&bytes)? {
                if tx.send(Ok(event)).await.is_err() {
                    return Ok(());
                }
            }
        }

        for event in parser.flush()? {
            if tx.send(Ok(event)).await.is_err() {
                return Ok(());
            }
        }

        drop(tx.send(Ok(ResponseEvent::Completed(parser.finish()))).await);
        Ok(())
    }
}

// ── Request Wire Types ──

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Content>,
    contents: Vec<Content>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolGroup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<Part>,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Part {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    function_call: Option<FunctionCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    function_response: Option<FunctionResponse>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct FunctionCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    #[serde(default)]
    args: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct FunctionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    response: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolGroup {
    function_declarations: Vec<FunctionDeclaration>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FunctionDeclaration {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    max_output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<ThinkingConfig>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThinkingConfig {
    include_thoughts: bool,
}

fn build_request(request: &Request<'_>) -> GenerateContentRequest {
    let mut system_parts = Vec::new();
    if !request.system.stable.is_empty() {
        system_parts.push(Part {
            text: Some(request.system.stable.clone()),
            ..Part::default()
        });
    }
    if !request.system.dynamic.is_empty() {
        system_parts.push(Part {
            text: Some(request.system.dynamic.clone()),
            ..Part::default()
        });
    }
    let system_instruction = (!system_parts.is_empty()).then_some(Content {
        role: None,
        parts: system_parts,
    });

    let tool_names = collect_tool_names(request.messages);
    let mut contents = Vec::new();
    if let Some(ctx) = request.user_context
        && !ctx.is_empty()
    {
        contents.push(Content {
            role: Some("user".to_owned()),
            parts: vec![Part {
                text: Some(ctx.to_owned()),
                ..Part::default()
            }],
        });
    }
    for message in request.messages {
        let parts = convert_blocks(&message.content, &tool_names);
        if parts.is_empty() {
            continue;
        }
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "model",
        };
        contents.push(Content {
            role: Some(role.to_owned()),
            parts,
        });
    }

    let tools = if request.tools.is_empty() {
        Vec::new()
    } else {
        vec![ToolGroup {
            function_declarations: request.tools.iter().copied().map(convert_tool).collect(),
        }]
    };

    let thinking_config = request.settings.show_thinking().then_some(ThinkingConfig {
        include_thoughts: true,
    });

    GenerateContentRequest {
        system_instruction,
        contents,
        tools,
        generation_config: Some(GenerationConfig {
            max_output_tokens: request.settings.max_tokens(),
            thinking_config,
        }),
    }
}

fn collect_tool_names(messages: &[Message]) -> HashMap<&str, &str> {
    let mut names = HashMap::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                names.insert(id.as_str(), name.as_str());
            }
        }
    }
    names
}

fn convert_blocks(blocks: &[ContentBlock], tool_names: &HashMap<&str, &str>) -> Vec<Part> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } => parts.push(Part {
                text: Some(text.clone()),
                ..Part::default()
            }),
            ContentBlock::ToolUse { id, name, input } => parts.push(Part {
                function_call: Some(FunctionCall {
                    id: Some(id.clone()),
                    name: name.clone(),
                    args: input.clone(),
                }),
                ..Part::default()
            }),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let name = tool_names
                    .get(tool_use_id.as_str())
                    .copied()
                    .unwrap_or(tool_use_id.as_str())
                    .to_owned();
                let response = if *is_error {
                    serde_json::json!({ "error": content })
                } else {
                    serde_json::json!({ "output": content })
                };
                parts.push(Part {
                    function_response: Some(FunctionResponse {
                        id: Some(tool_use_id.clone()),
                        name,
                        response,
                    }),
                    ..Part::default()
                });
            }
            ContentBlock::Thinking { thinking, replay } if replay.wire == WireKind::Google => {
                parts.push(Part {
                    text: (!thinking.is_empty()).then(|| thinking.clone()),
                    thought: Some(true),
                    thought_signature: (!replay.payload.is_empty()).then(|| replay.payload.clone()),
                    ..Part::default()
                });
            }
            ContentBlock::RedactedThinking { replay }
                if replay.wire == WireKind::Google && !replay.payload.is_empty() =>
            {
                parts.push(Part {
                    thought: Some(true),
                    thought_signature: Some(replay.payload.clone()),
                    ..Part::default()
                });
            }
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ServerToolUse { .. }
            | ContentBlock::ServerToolResult { .. } => {}
        }
    }
    parts
}

fn convert_tool(tool: &ToolDefinition) -> FunctionDeclaration {
    FunctionDeclaration {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.input_schema.clone(),
    }
}

// ── Response SSE Parsing ──

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    content: Option<Content>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[expect(
    clippy::struct_field_names,
    reason = "mirrors Gemini usageMetadata JSON field names"
)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageMetadata {
    #[serde(default)]
    prompt_token_count: u32,
    #[serde(default)]
    cached_content_token_count: u32,
    #[serde(default)]
    candidates_token_count: u32,
    #[serde(default)]
    thoughts_token_count: u32,
}

struct SseParser {
    model: String,
    line_buf: Vec<u8>,
    content: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    has_tool_use: bool,
    call_counter: usize,
}

impl SseParser {
    fn new(model: String) -> Self {
        Self {
            model,
            line_buf: Vec::new(),
            content: Vec::new(),
            stop_reason: None,
            has_tool_use: false,
            call_counter: 0,
        }
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> Result<Vec<ResponseEvent>> {
        self.line_buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(newline) = self.line_buf.iter().position(|&b| b == b'\n') {
            let mut raw_line: Vec<u8> = self.line_buf.drain(..=newline).collect();
            raw_line.pop(); // remove '\n'
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            let line = String::from_utf8_lossy(&raw_line);
            events.extend(self.feed_line(&line)?);
        }
        Ok(events)
    }

    fn flush(&mut self) -> Result<Vec<ResponseEvent>> {
        if self.line_buf.is_empty() {
            return Ok(Vec::new());
        }
        let mut raw_line = std::mem::take(&mut self.line_buf);
        if raw_line.last() == Some(&b'\r') {
            raw_line.pop();
        }
        let line = String::from_utf8_lossy(&raw_line);
        if line.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.feed_line(&line)
    }

    fn feed_line(&mut self, line: &str) -> Result<Vec<ResponseEvent>> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(Vec::new());
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return Ok(Vec::new());
        }
        let chunk: GenerateContentResponse =
            serde_json::from_str(payload).context("failed to parse Gemini SSE payload")?;
        Ok(self.apply_chunk(chunk))
    }

    fn apply_chunk(&mut self, chunk: GenerateContentResponse) -> Vec<ResponseEvent> {
        let mut events = Vec::new();
        if let Some(usage) = chunk.usage_metadata {
            events.push(ResponseEvent::Usage(TokenUsage {
                input_tokens: usage.prompt_token_count,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: usage.cached_content_token_count,
                output_tokens: usage
                    .candidates_token_count
                    .saturating_add(usage.thoughts_token_count),
            }));
        }

        if let Some(candidate) = chunk.candidates.into_iter().next() {
            if let Some(content) = candidate.content {
                for part in content.parts {
                    self.apply_part(part, &mut events);
                }
            }
            if let Some(reason) = candidate.finish_reason {
                self.stop_reason = Some(map_finish_reason(&reason, self.has_tool_use));
            }
        }
        events
    }

    fn apply_part(&mut self, part: Part, events: &mut Vec<ResponseEvent>) {
        if part.thought == Some(true) {
            let text = part.text.unwrap_or_default();
            let signature = part.thought_signature.unwrap_or_default();
            if !text.is_empty() {
                events.push(ResponseEvent::Thinking(text.clone()));
            }
            if text.is_empty() && !signature.is_empty() {
                self.content.push(ContentBlock::RedactedThinking {
                    replay: Replay {
                        wire: WireKind::Google,
                        model: self.model.clone(),
                        payload: signature,
                    },
                });
            } else {
                self.append_thinking(&text, &signature);
            }
            return;
        }

        if let Some(text) = part.text {
            if !text.is_empty() {
                events.push(ResponseEvent::Text(text.clone()));
            }
            if let Some(ContentBlock::Text {
                text: existing,
                origin: None,
            }) = self.content.last_mut()
            {
                existing.push_str(&text);
            } else {
                self.content.push(ContentBlock::text(text));
            }
        }

        if let Some(fc) = part.function_call {
            self.has_tool_use = true;
            let id = fc.id.unwrap_or_else(|| {
                let id = format!("call_{}", self.call_counter);
                self.call_counter += 1;
                id
            });
            self.content.push(ContentBlock::ToolUse {
                id,
                name: fc.name,
                input: fc.args,
            });
        }
    }

    fn append_thinking(&mut self, text: &str, signature: &str) {
        if let Some(ContentBlock::Thinking { thinking, replay }) = self.content.last_mut()
            && replay.wire == WireKind::Google
        {
            thinking.push_str(text);
            if !signature.is_empty() {
                signature.clone_into(&mut replay.payload);
            }
            return;
        }
        self.content.push(ContentBlock::Thinking {
            thinking: text.to_owned(),
            replay: Replay {
                wire: WireKind::Google,
                model: self.model.clone(),
                payload: signature.to_owned(),
            },
        });
    }

    fn finish(self) -> Response {
        Response {
            content: self.content,
            parse_errors: HashMap::new(),
            stop_reason: self.stop_reason,
            stop_details: None,
        }
    }
}

fn map_finish_reason(reason: &str, has_tool_use: bool) -> StopReason {
    match reason {
        "STOP" if has_tool_use => StopReason::ToolUse,
        "STOP" => StopReason::EndTurn,
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            StopReason::Refusal
        }
        _ => StopReason::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::auth::{Auth, AuthSource};
    use crate::config::ProviderWire;
    use crate::model::ModelSettings;
    use crate::prompt::SystemPrompt;

    #[test]
    fn serializes_request_with_system_thinking_and_tools() {
        let auth = Auth::test(AuthSource::ApiKeyEnv, "test-key");
        let settings = ModelSettings::test("gemini-2.5-pro");
        let system = SystemPrompt {
            stable: "You are helpful.".to_owned(),
            dynamic: "CWD: /repo".to_owned(),
        };
        let tool = ToolDefinition {
            name: "read_file".to_owned(),
            description: "Read a file".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
            }),
        };
        let messages = vec![
            Message::user("Read foo.rs"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "Checking file".to_owned(),
                        replay: Replay {
                            wire: WireKind::Google,
                            model: "gemini-2.5-pro".to_owned(),
                            payload: "sig-123".to_owned(),
                        },
                    },
                    ContentBlock::tool_use("call_1", "read_file", json!({ "path": "foo.rs" })),
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("call_1", "fn main() {}", false)],
            },
        ];

        let req = Request {
            session_id: "sess-1",
            auth: &auth,
            settings: &settings,
            system: &system,
            user_context: Some("Context note"),
            messages: &messages,
            tools: &[&tool],
            cache_tail: false,
        };

        let wire = serde_json::to_value(build_request(&req)).unwrap();
        assert_eq!(
            wire["systemInstruction"]["parts"][0]["text"],
            "You are helpful."
        );
        assert_eq!(wire["systemInstruction"]["parts"][1]["text"], "CWD: /repo");
        assert_eq!(wire["contents"][0]["role"], "user");
        assert_eq!(wire["contents"][0]["parts"][0]["text"], "Context note");
        assert_eq!(wire["contents"][2]["role"], "model");
        assert_eq!(wire["contents"][2]["parts"][0]["thought"], true);
        assert_eq!(
            wire["contents"][2]["parts"][0]["thoughtSignature"],
            "sig-123"
        );
        assert_eq!(
            wire["contents"][2]["parts"][1]["functionCall"]["name"],
            "read_file"
        );
        assert_eq!(
            wire["contents"][3]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
        assert_eq!(
            wire["tools"][0]["functionDeclarations"][0]["name"],
            "read_file"
        );
    }

    #[test]
    fn parses_sse_thinking_text_tool_calls_and_usage() {
        let mut parser = SseParser::new("gemini-2.5-pro".to_owned());

        let chunk1 = r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"Plan...","thoughtSignature":"sig-abc"}]}}],"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":20,"candidatesTokenCount":5,"thoughtsTokenCount":10}}"#;
        let chunk2 = r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Calling tool"},{"functionCall":{"id":"fc_1","name":"read_file","args":{"path":"a.rs"}}}]},"finishReason":"STOP"}]}"#;

        let events1 = parser.feed_line(chunk1).unwrap();
        assert_eq!(
            events1,
            vec![
                ResponseEvent::Usage(TokenUsage {
                    input_tokens: 100,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 20,
                    output_tokens: 15,
                }),
                ResponseEvent::Thinking("Plan...".to_owned()),
            ]
        );

        let events2 = parser.feed_line(chunk2).unwrap();
        assert_eq!(
            events2,
            vec![ResponseEvent::Text("Calling tool".to_owned())]
        );

        let response = parser.finish();
        assert_eq!(response.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(
            response.content,
            vec![
                ContentBlock::Thinking {
                    thinking: "Plan...".to_owned(),
                    replay: Replay {
                        wire: WireKind::Google,
                        model: "gemini-2.5-pro".to_owned(),
                        payload: "sig-abc".to_owned(),
                    },
                },
                ContentBlock::text("Calling tool"),
                ContentBlock::tool_use("fc_1", "read_file", json!({ "path": "a.rs" })),
            ]
        );
    }

    #[test]
    fn preserves_multibyte_utf8_split_across_sse_chunks() {
        let mut parser = SseParser::new("gemini-2.5-pro".to_owned());
        let line = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"🦀你好\"}]},\"finishReason\":\"STOP\"}]}\n";
        let bytes = line.as_bytes();
        // Split right inside the 4-byte UTF-8 sequence for '🦀'.
        let crab_pos = line.find('🦀').unwrap();
        let split_at = crab_pos + 2;

        assert_eq!(parser.feed_bytes(&bytes[..split_at]).unwrap(), Vec::new());
        let events = parser.feed_bytes(&bytes[split_at..]).unwrap();
        assert_eq!(events, vec![ResponseEvent::Text("🦀你好".to_owned())]);
        let response = parser.finish();
        assert_eq!(response.content, vec![ContentBlock::text("🦀你好")]);
    }

    #[tokio::test]
    async fn streams_over_http_with_api_key_and_extra_headers() {
        let server = MockServer::start().await;
        let sse_body = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"world\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/models/gemini-2.5-flash:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("x-goog-api-key", "gm-secret"))
            .and(header("x-custom", "yes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some(server.uri()),
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::from([("x-custom".to_owned(), "yes".to_owned())]),
            extra_ca_certs: None,
            no_proxy: true,
        };
        let client = Client::from_config(&config).unwrap();
        let auth = Auth::test(AuthSource::ApiKeyEnv, "gm-secret");
        let settings = ModelSettings::test("gemini-2.5-flash");
        let system = SystemPrompt::default();
        let messages = vec![Message::user("Hi")];
        let request = Request {
            session_id: "sess-1",
            auth: &auth,
            settings: &settings,
            system: &system,
            user_context: None,
            messages: &messages,
            tools: &[],
            cache_tail: false,
        };

        let mut rx = client.stream(request).unwrap();
        let mut events = Vec::new();
        while let Some(item) = rx.recv().await {
            events.push(item.unwrap());
        }

        assert_eq!(
            events,
            vec![
                ResponseEvent::Text("Hello ".to_owned()),
                ResponseEvent::Text("world".to_owned()),
                ResponseEvent::Completed(Response {
                    content: vec![ContentBlock::text("Hello world")],
                    parse_errors: HashMap::new(),
                    stop_reason: Some(StopReason::EndTurn),
                    stop_details: None,
                }),
            ]
        );
    }
}
