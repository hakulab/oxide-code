//! Native Google Gemini streaming wire implementation.

use std::collections::{HashMap, VecDeque};

use async_trait::async_trait;
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, SseParser, StopReason,
    Usage, Wire, build_http_client, extract_base64_attachment, has_extra_header,
    resolve_credential, send_with_retry, sse_event_stream,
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
}

#[async_trait]
impl Wire for GoogleWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let url = self.endpoint(&req.model);
        let body = GeminiRequest::from_request(&req)?;

        let has_auth_header = has_extra_header(&self.config, "authorization")
            || has_extra_header(&self.config, "x-goog-api-key");

        let auth_header = if !has_auth_header
            && let Some(credential) = resolve_credential(&self.config, "GEMINI_API_KEY").await?
        {
            match self.auth_style {
                GoogleAuthStyle::ApiKeyHeader => Some((
                    "x-goog-api-key",
                    super::header_value("x-goog-api-key", &credential)?,
                )),
                GoogleAuthStyle::Bearer => Some((
                    AUTHORIZATION.as_str(),
                    super::header_value(AUTHORIZATION.as_str(), &format!("Bearer {credential}"))?,
                )),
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

        Ok(sse_event_stream(response, GoogleSseParser::default()))
    }
}

#[derive(Default)]
struct GoogleSseParser {
    call_counter: u64,
    saw_tool_call: bool,
}

impl SseParser for GoogleSseParser {
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        match serde_json::from_str::<GeminiChunk>(payload) {
            Ok(chunk) => self.emit_chunk(chunk, pending),
            Err(err) => pending.push_back(Err(ClientError::StreamParse(format!(
                "failed to parse Gemini SSE chunk: {err}"
            )))),
        }
    }
}

impl GoogleSseParser {
    fn emit_chunk(
        &mut self,
        chunk: GeminiChunk,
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
            pending.push_back(Ok(ResponseEvent::Usage(Usage {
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
            pending.push_back(Ok(ResponseEvent::Done(stop)));
        }
    }

    fn emit_part(
        &mut self,
        part: GeminiResponsePart,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        if let Some(call) = part.function_call {
            self.saw_tool_call = true;
            let id = call.id.unwrap_or_else(|| {
                self.call_counter += 1;
                format!("call_{}", self.call_counter)
            });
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
        let mut call_names: HashMap<&'a str, &'a str> = HashMap::new();
        for msg in &req.messages {
            for block in &msg.content {
                if let ContentBlock::ToolCall { id, name, .. } = block {
                    call_names.insert(id.as_str(), name.as_str());
                }
            }
        }

        let system_instruction = req.system.as_deref().map(|text| GeminiContent {
            role: None,
            parts: vec![GeminiPart::text(text)],
        });

        let contents = req
            .messages
            .iter()
            .map(|msg| GeminiContent::from_message(msg, &call_names))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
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

        let thinking_config = req.reasoning_effort.map(|effort| {
            let level = match effort {
                ReasoningEffort::Off => {
                    return GeminiThinkingConfig {
                        thinking_level: None,
                        thinking_budget: Some(0),
                        include_thoughts: None,
                    };
                }
                ReasoningEffort::Minimal => "MINIMAL",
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
        call_names: &HashMap<&'a str, &'a str>,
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

#[derive(Debug, Serialize)]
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
            inline_data: None,
            thought: None,
            thought_signature: None,
            function_call: None,
            function_response: None,
        }
    }

    fn from_block(
        block: &'a ContentBlock,
        call_names: &HashMap<&'a str, &'a str>,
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
                        text: None,
                        inline_data: Some(GeminiInlineData {
                            mime_type: normalized,
                            data,
                        }),
                        thought: None,
                        thought_signature: None,
                        function_call: None,
                        function_response: None,
                    }))
                } else {
                    Err(ClientError::UnsupportedContent(format!(
                        "unsupported attachment media type `{media_type}` on the Google wire"
                    )))
                }
            }

            ContentBlock::Reasoning { text, signature } => Ok(Some(Self {
                text: Some(text.as_str()),
                inline_data: None,
                thought: Some(true),
                thought_signature: signature.as_deref(),
                function_call: None,
                function_response: None,
            })),

            ContentBlock::RedactedReasoning { .. } => Ok(None),

            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            } => Ok(Some(Self {
                text: None,
                inline_data: None,
                thought: None,
                thought_signature: thought_signature.as_deref(),
                function_call: Some(GeminiFunctionCallOut {
                    id: Some(id.as_str()),
                    name: name.as_str(),
                    args: arguments,
                }),
                function_response: None,
            })),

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
                    text: None,
                    inline_data: None,
                    thought: None,
                    thought_signature: None,
                    function_call: None,
                    function_response: Some(GeminiFunctionResponseOut {
                        id: Some(call_id.as_str()),
                        name,
                        response,
                    }),
                }))
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct GeminiFunctionCallOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    name: &'a str,
    args: &'a Value,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionResponseOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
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
mod tests;
