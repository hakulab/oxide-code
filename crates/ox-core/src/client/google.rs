//! Native Google Gemini streaming wire implementation.

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::Stream;
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::auth::{CredentialCache, WireAuthSpec};
use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, post_sse,
    sse_event_stream_from_bytes,
};
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::{ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the Google Gemini API.
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Authentication header style used by [`GoogleWire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoogleAuthStyle {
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
    credentials: CredentialCache,
    auth_style: GoogleAuthStyle,
}

impl GoogleWire {
    /// Creates a new [`GoogleWire`] from a [`ProviderConfig`].
    ///
    /// Uses `Authorization: Bearer` when `auth_command` is configured without a static API key, and
    /// `x-goog-api-key` otherwise.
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
            credentials: CredentialCache::new(),
            auth_style,
        })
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
}

#[async_trait]
impl Wire for GoogleWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint(&req.model);
        let body = GeminiRequest::from_request(&req)?;
        let (token_header, bearer) = match self.auth_style {
            GoogleAuthStyle::ApiKeyHeader => ("x-goog-api-key", false),
            GoogleAuthStyle::Bearer => (AUTHORIZATION.as_str(), true),
        };
        post_sse(
            &self.http,
            &self.config,
            &self.credentials,
            WireAuthSpec {
                existing_auth_headers: ProviderWire::Google.auth_header_names(),
                env_var: ProviderWire::Google.fallback_env_var(),
                token_header,
                bearer,
                default_headers: &[],
            },
            &url,
            &body,
            GoogleSseParser::default(),
        )
        .await
    }
}

/// Parses a byte chunk stream of Google Gemini SSE frames into [`ResponseEvent`] items.
pub fn parse_sse_stream<S, B, E>(byte_stream: S) -> EventStream
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: Into<ClientError> + Send + 'static,
{
    sse_event_stream_from_bytes(byte_stream, GoogleSseParser::default())
}

static SYNTHETIC_CALL_PREFIX: OnceLock<String> = OnceLock::new();
static SYNTHETIC_CALL_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_synthetic_call_id() -> String {
    let prefix = SYNTHETIC_CALL_PREFIX.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let pid = std::process::id();
        format!("call_{nanos:x}_{pid:x}")
    });
    let seq = SYNTHETIC_CALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{seq}")
}

#[derive(Default)]
struct GoogleSseParser {
    latest_usage: Option<Usage>,
    saw_tool_call: bool,
    saw_terminal: bool,
}

impl SseParser for GoogleSseParser {
    const PROVIDER: &'static str = "Gemini";
    type Event = GeminiChunk;

    fn on_event(
        &mut self,
        chunk: Self::Event,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let mut finish_reasons = Vec::new();

        for candidate in chunk.candidates.unwrap_or_default() {
            if let Some(content) = candidate.content {
                for part in content.parts.unwrap_or_default() {
                    self.emit_part(part, pending);
                }
            }

            if let Some(reason) = candidate.finish_reason {
                finish_reasons.push(reason);
            }
        }

        if let Some(usage) = chunk.usage_metadata {
            let cache_read_tokens = usage.cached_content.unwrap_or(0);
            let reasoning_tokens = usage.thoughts.unwrap_or(0);
            self.latest_usage = Some(Usage {
                input_tokens: usage.prompt.unwrap_or(0).saturating_sub(cache_read_tokens),
                output_tokens: usage
                    .candidates
                    .unwrap_or(0)
                    .saturating_add(reasoning_tokens),
                reasoning_tokens,
                cache_read_tokens,
                cache_write_tokens: 0,
            });
        }

        for reason in finish_reasons {
            self.saw_terminal = true;
            if let Some(usage) = self.latest_usage.take() {
                pending.push_back(Ok(ResponseEvent::Usage(usage)));
            }
            let stop = match reason.as_str() {
                "STOP" if self.saw_tool_call => StopReason::ToolUse,
                "STOP" => StopReason::EndTurn,
                "MAX_TOKENS" => StopReason::MaxTokens,
                other => StopReason::Other(other.to_owned()),
            };
            pending.push_back(Ok(ResponseEvent::Done(stop)));
        }
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        if self.saw_terminal {
            if let Some(usage) = self.latest_usage.take() {
                pending.push_back(Ok(ResponseEvent::Usage(usage)));
            }
        } else {
            pending.push_back(Err(ClientError::StreamParse(
                "stream ended unexpectedly before completion".into(),
            )));
        }
    }
}

impl GoogleSseParser {
    fn emit_part(
        &mut self,
        part: GeminiResponsePart,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(call) = part.function_call {
            self.saw_tool_call = true;
            let id = call.id.unwrap_or_else(next_synthetic_call_id);
            pending.push_back(Ok(ResponseEvent::ToolCall {
                id,
                name: call.name,
                arguments: call
                    .args
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
                thought_signature: part.thought_signature,
            }));
            return;
        }

        if part.thought.unwrap_or(false)
            || (part.text.is_none() && part.thought_signature.is_some())
        {
            let text = part.text.unwrap_or_default();
            if !text.is_empty() || part.thought_signature.is_some() {
                pending.push_back(Ok(ResponseEvent::ReasoningDelta {
                    text,
                    signature: part.thought_signature,
                }));
            }
            return;
        }

        if let Some(text) = part.text
            && !text.is_empty()
        {
            pending.push_back(Ok(ResponseEvent::TextDelta(text)));
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent<'a>>,
    contents: Vec<GeminiContent<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<GeminiTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
}

impl<'a> GeminiRequest<'a> {
    fn from_request(req: &'a Request) -> Result<Self, ClientError> {
        let system_instruction = req.system.as_deref().map(|text| GeminiContent {
            role: None,
            parts: vec![GeminiPart::text(text)],
        });

        let mut call_names: HashMap<&'a str, &'a str> = HashMap::new();
        let mut contents = Vec::with_capacity(req.messages.len());
        for msg in &req.messages {
            let content = GeminiContent::from_message(msg, &mut call_names)?;
            if !content.parts.is_empty() {
                contents.push(content);
            }
        }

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

        let thinking_config = req.reasoning_effort.map(|effort| {
            let level = match effort {
                ReasoningEffort::Off => {
                    return GeminiThinkingConfig {
                        thinking_level: None,
                        thinking_budget: Some(0),
                        include_thoughts: None,
                    };
                }
                ReasoningEffort::Low => "LOW",
                ReasoningEffort::Medium => "MEDIUM",
                ReasoningEffort::High => "HIGH",
                ReasoningEffort::Xhigh | ReasoningEffort::Max => "XHIGH",
            };
            GeminiThinkingConfig {
                thinking_level: Some(level),
                thinking_budget: None,
                include_thoughts: Some(true),
            }
        });
        let generation_config = if req.max_output_tokens.is_some() || thinking_config.is_some() {
            Some(GeminiGenerationConfig {
                max_output_tokens: req.max_output_tokens,
                thinking_config,
            })
        } else {
            None
        };

        Ok(Self {
            system_instruction,
            contents,
            tools,
            generation_config,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiContent<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    parts: Vec<GeminiPart<'a>>,
}

impl<'a> GeminiContent<'a> {
    fn from_message(
        msg: &'a Message,
        call_names: &mut HashMap<&'a str, &'a str>,
    ) -> Result<Self, ClientError> {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "model",
        };
        let mut parts = Vec::new();
        for block in &msg.content {
            if let Some(part) = GeminiPart::from_block(block, call_names)? {
                parts.push(part);
            }
        }
        Ok(Self {
            role: Some(role),
            parts,
        })
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_data: Option<GeminiInlineData<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCallOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponseOut<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiInlineData<'a> {
    mime_type: String,
    data: &'a str,
}

impl<'a> GeminiPart<'a> {
    fn text(text: &'a str) -> Self {
        Self {
            text: Some(text),
            ..Self::default()
        }
    }

    fn from_block(
        block: &'a ContentBlock,
        call_names: &mut HashMap<&'a str, &'a str>,
    ) -> Result<Option<Self>, ClientError> {
        match block {
            ContentBlock::Text { text } => Ok(Some(Self::text(text.as_str()))),

            ContentBlock::Attachment {
                media_type, source, ..
            } => {
                let (normalized, data) = extract_base64_attachment("Google", media_type, source)?;
                if normalized.starts_with("image/")
                    || normalized == "application/pdf"
                    || normalized.starts_with("audio/")
                    || normalized.starts_with("video/")
                {
                    Ok(Some(Self {
                        inline_data: Some(GeminiInlineData {
                            mime_type: normalized,
                            data,
                        }),
                        ..Self::default()
                    }))
                } else {
                    Err(ClientError::UnsupportedContent(format!(
                        "unsupported attachment media type `{media_type}` on the Google wire"
                    )))
                }
            }

            ContentBlock::Reasoning { text, signature } => Ok(Some(Self {
                text: Some(text.as_str()),
                thought: Some(true),
                thought_signature: signature.as_deref(),
                ..Self::default()
            })),

            ContentBlock::RedactedReasoning { .. } => Ok(None),

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            } => {
                call_names.insert(id.as_str(), name.as_str());
                Ok(Some(Self {
                    thought_signature: thought_signature.as_deref(),
                    function_call: Some(GeminiFunctionCallOut {
                        id: id.as_str(),
                        name: name.as_str(),
                        args: arguments,
                    }),
                    ..Self::default()
                }))
            }

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => {
                let name = call_names
                    .get(call_id.as_str())
                    .copied()
                    .unwrap_or(call_id.as_str());
                let response = if *is_error {
                    GeminiToolResponsePayload::Error {
                        error: content.as_str(),
                    }
                } else {
                    GeminiToolResponsePayload::Output {
                        output: content.as_str(),
                    }
                };
                Ok(Some(Self {
                    function_response: Some(GeminiFunctionResponseOut {
                        id: call_id.as_str(),
                        name,
                        response,
                    }),
                    ..Self::default()
                }))
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct GeminiFunctionCallOut<'a> {
    id: &'a str,
    name: &'a str,
    args: &'a Value,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionResponseOut<'a> {
    id: &'a str,
    name: &'a str,
    response: GeminiToolResponsePayload<'a>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum GeminiToolResponsePayload<'a> {
    Output { output: &'a str },
    Error { error: &'a str },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiTool<'a> {
    function_declarations: Vec<GeminiFunctionDeclaration<'a>>,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionDeclaration<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> GeminiFunctionDeclaration<'a> {
    fn from_spec(spec: &'a ToolSpec) -> Self {
        Self {
            name: spec.name.as_str(),
            description: spec.description.as_str(),
            parameters: &spec.input_schema,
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
pub(crate) fn serialize_request_json(req: &Request) -> Result<String, ClientError> {
    let wire_req = GeminiRequest::from_request(req)?;
    serde_json::to_string(&wire_req).map_err(|err| ClientError::StreamParse(err.to_string()))
}

#[cfg(test)]
mod tests;
