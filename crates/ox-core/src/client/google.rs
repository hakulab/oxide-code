//! Native Google Gemini streaming wire implementation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::Stream;
use ox_protocol::plugin::ProviderWireHints;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::client::auth::{AuthPluginRegistry, CredentialCache};
use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, post_sse, serialize_with_extra_body,
    sse_event_stream_from_bytes,
};
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::{ContentBlock, Message, Role, ToolSpec};

/// Default base URL for the Google Gemini API.
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Streaming client for the native Google Gemini API.
///
/// By default, tokens resolved from dynamic authentication (`auth_plugin` or `auth_command`) are
/// sent as `Authorization: Bearer`, while static API keys, key files, and environment variables
/// are sent as `x-goog-api-key`.
#[derive(Debug, Clone)]
pub struct GoogleWire {
    http: reqwest::Client,
    config: ProviderConfig,
    credentials: CredentialCache,
}

impl GoogleWire {
    /// Creates a new [`GoogleWire`] from a [`ProviderConfig`].
    #[cfg(test)]
    pub(super) fn new(config: ProviderConfig) -> Result<Self, ClientError> {
        Self::with_auth(None, config, None)
    }

    /// Creates a new [`GoogleWire`] with an optional provider name and [`AuthPluginRegistry`].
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

    fn endpoint(&self, model: &str, dynamic_base_url: Option<&str>) -> Result<String, ClientError> {
        if model.is_empty()
            || matches!(model, "." | "..")
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
        {
            return Err(ClientError::InvalidModel(model.to_owned()));
        }
        let base = self
            .config
            .base_url
            .as_deref()
            .or(dynamic_base_url)
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        Ok(format!(
            "{base}/models/{model}:streamGenerateContent?alt=sse"
        ))
    }
}

#[async_trait]
impl Wire for GoogleWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        post_sse(
            &self.http,
            &self.config,
            &self.credentials,
            |auth| {
                let url = self.endpoint(&req.model, auth.base_url.as_deref())?;
                let wire_req = GeminiRequest::from_request(&req, auth.wire_hints)?;
                let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
                Ok((url, body))
            },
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

#[derive(Default)]
struct GoogleSseParser {
    latest_usage: Option<Usage>,
    saw_tool_call: bool,
    saw_terminal: bool,
    emitted_grounding_queries: bool,
    emitted_grounding_urls: HashSet<String>,
}

impl SseParser for GoogleSseParser {
    const PROVIDER: &'static str = "Gemini";
    type Event = GeminiChunk;

    fn on_event(
        &mut self,
        _event_name: Option<&str>,
        chunk: Self::Event,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(error) = chunk.error {
            self.saw_terminal = true;
            let mut parts = Vec::new();
            if let Some(status) = error.status.as_deref().filter(|s| !s.is_empty()) {
                parts.push(status.to_owned());
            }
            if let Some(code) = error.code {
                parts.push(format!("code {code}"));
            }
            let header = if parts.is_empty() {
                "Gemini stream error".to_owned()
            } else {
                let details = parts.join(", ");
                format!("Gemini stream error ({details})")
            };
            let detail = match error.message.as_deref().filter(|s| !s.is_empty()) {
                Some(msg) => format!("{header}: {msg}"),
                None => header,
            };
            pending.push_back(Err(ClientError::StreamParse(detail)));
            return;
        }

        if let Some(feedback) = chunk.prompt_feedback
            && let Some(reason) = feedback.block_reason.as_deref().filter(|s| !s.is_empty())
        {
            self.saw_terminal = true;
            let detail = match feedback
                .block_reason_message
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                Some(msg) => format!("Gemini prompt blocked ({reason}): {msg}"),
                None => format!("Gemini prompt blocked ({reason})"),
            };
            pending.push_back(Err(ClientError::StreamParse(detail)));
            return;
        }

        let mut finish_reasons = Vec::new();

        for candidate in chunk.candidates.unwrap_or_default() {
            if let Some(content) = candidate.content {
                for part in content.parts.unwrap_or_default() {
                    self.emit_part(part, pending);
                }
            }

            if let Some(grounding) = candidate.grounding_metadata {
                self.emit_grounding_metadata(&grounding, pending);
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
            || (part.text.as_deref().is_none_or(str::is_empty) && part.thought_signature.is_some())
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

    fn emit_grounding_metadata(
        &mut self,
        grounding: &Value,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        let mut normalized_chunks = Vec::new();
        if let Some(chunks) = grounding.get("groundingChunks").and_then(Value::as_array) {
            for chunk in chunks {
                let Some(web) = chunk.get("web") else {
                    continue;
                };
                let Some(uri) = web
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let title = web
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let mut citation = Map::new();
                citation.insert(
                    "type".to_owned(),
                    Value::String("google_grounding".to_owned()),
                );
                citation.insert("url".to_owned(), Value::String(uri.to_owned()));
                if let Some(title) = title {
                    citation.insert("title".to_owned(), Value::String(title.to_owned()));
                }
                let citation_value = Value::Object(citation);
                normalized_chunks.push(citation_value.clone());
                if self.emitted_grounding_urls.insert(uri.to_owned()) {
                    pending.push_back(Ok(ResponseEvent::Citation(citation_value)));
                }
            }
        }

        if !self.emitted_grounding_queries
            && let Some(queries) = grounding
                .get("webSearchQueries")
                .and_then(Value::as_array)
                .filter(|q| !q.is_empty())
        {
            self.emitted_grounding_queries = true;
            let id = next_synthetic_call_id();
            pending.push_back(Ok(ResponseEvent::ServerToolUse {
                id: id.clone(),
                name: "google_search".to_owned(),
                input: json!({ "queries": queries }),
                wire: Some(ProviderWire::Google),
                extra: Map::new(),
            }));

            pending.push_back(Ok(ResponseEvent::ServerToolResult {
                tool_use_id: id,
                content: json!({ "grounding_chunks": normalized_chunks }),
                is_error: false,
                wire: Some(ProviderWire::Google),
                extra: Map::new(),
            }));
        }
    }
}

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

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent<'a>>,
    contents: Vec<GeminiContent<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<GeminiToolEntry<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
}

impl<'a> GeminiRequest<'a> {
    fn from_request(req: &'a Request, hints: ProviderWireHints) -> Result<Self, ClientError> {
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

        let mut tools = Vec::new();
        if !req.tools.is_empty() {
            tools.push(GeminiToolEntry::Functions(GeminiTool {
                function_declarations: req
                    .tools
                    .iter()
                    .map(GeminiFunctionDeclaration::from_spec)
                    .collect(),
            }));
        }
        tools.extend(req.server_tools.iter().map(GeminiToolEntry::Server));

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
        let max_output_tokens = if hints.omit_max_output_tokens {
            None
        } else {
            req.max_output_tokens
        };
        let generation_config = if max_output_tokens.is_some() || thinking_config.is_some() {
            Some(GeminiGenerationConfig {
                max_output_tokens,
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
            ContentBlock::Text { text, .. } => Ok(Some(Self::text(text.as_str()))),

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

            ContentBlock::RedactedReasoning { .. }
            | ContentBlock::ServerToolUse { .. }
            | ContentBlock::ServerToolResult { .. } => Ok(None),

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
#[serde(untagged)]
enum GeminiToolEntry<'a> {
    Functions(GeminiTool<'a>),
    Server(&'a Value),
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
    error: Option<GeminiError>,
    prompt_feedback: Option<GeminiPromptFeedback>,
}

#[derive(Debug, Deserialize)]
struct GeminiError {
    code: Option<i64>,
    status: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPromptFeedback {
    block_reason: Option<String>,
    block_reason_message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: Option<GeminiResponseContent>,
    finish_reason: Option<String>,
    grounding_metadata: Option<Value>,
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
    let wire_req = GeminiRequest::from_request(req, ProviderWireHints::default())?;
    let body = serialize_with_extra_body(wire_req, &req.extra_body)?;
    serde_json::to_string(&body).map_err(|err| ClientError::StreamParse(err.to_string()))
}

#[cfg(test)]
mod tests;
