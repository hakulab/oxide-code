//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, BufReader, Lines};

use ox_core::agent::{Agent, AgentEvent, AgentStopReason, CancellationToken};
use ox_core::attachments::load_attachment_from_path;
use ox_core::client::StopReason;
use ox_core::config::AttachmentsConfig;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_jsonrpc::{
    INTERNAL_ERROR as ERR_INTERNAL, INVALID_PARAMS as ERR_INVALID_PARAMS,
    INVALID_REQUEST as ERR_INVALID_REQUEST, METHOD_NOT_FOUND as ERR_METHOD_NOT_FOUND,
    Notification as RpcNotification, PARSE_ERROR as ERR_PARSE, Request as RpcRequest,
    Response as RpcResponse, RpcError,
};

const ACP_PROTOCOL_VERSION: u32 = 1;

/// Runs the ACP JSON-RPC 2.0 server on process stdin and stdout.
///
/// The `factory` closure builds an [`Agent`] for each prompt turn, receiving the session's
/// optional working directory override.
pub async fn run_stdio<F>(factory: F) -> Result<()>
where
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    serve_stdio(tokio::io::stdin(), tokio::io::stdout(), factory).await
}

/// Runs the ACP JSON-RPC 2.0 server over arbitrary async streams.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses and
/// `session/update` notifications to `writer` until `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F>(reader: R, writer: W, factory: F) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    let mut server = Server {
        lines: BufReader::new(reader).lines(),
        writer,
        factory,
        sessions: HashMap::new(),
        next_session_id: 1,
    };
    server.run().await
}

struct SessionState {
    cwd: Option<PathBuf>,
    messages: Vec<Message>,
}

struct Server<R, W, F> {
    lines: Lines<BufReader<R>>,
    writer: W,
    factory: F,
    sessions: HashMap<String, SessionState>,
    next_session_id: u64,
}

impl<R, W, F> Server<R, W, F>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    async fn run(&mut self) -> Result<()> {
        while let Some(line) = self.lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }

            if self.handle_line(&line).await? {
                break;
            }
        }
        Ok(())
    }

    async fn parse_request(&mut self, line: &str) -> Result<Option<RpcRequest>> {
        let req: RpcRequest = match serde_json::from_str(line) {
            Ok(req) => req,

            Err(err) => {
                self.write_error(None, ERR_PARSE, format!("parse error: {err}"))
                    .await?;
                return Ok(None);
            }
        };

        if !req.is_valid_version() {
            self.write_error(
                req.id,
                ERR_INVALID_REQUEST,
                format!("unsupported jsonrpc version `{}`", req.jsonrpc),
            )
            .await?;
            return Ok(None);
        }

        Ok(Some(req))
    }

    async fn handle_line(&mut self, line: &str) -> Result<bool> {
        let Some(req) = self.parse_request(line).await? else {
            return Ok(false);
        };

        match req.method.as_str() {
            "initialize" => {
                self.handle_initialize(req.id).await?;
                Ok(false)
            }

            "session/new" => {
                self.handle_session_new(req.id, req.params).await?;
                Ok(false)
            }

            "session/prompt" => self.handle_session_prompt(req.id, req.params).await,

            "session/cancel" => {
                self.handle_session_cancel(req.id, req.params).await?;
                Ok(false)
            }

            "shutdown" => {
                if let Some(id) = req.id {
                    self.write_result(id, json!({})).await?;
                }
                Ok(true)
            }

            other => {
                if req.id.is_some() {
                    self.write_error(
                        req.id,
                        ERR_METHOD_NOT_FOUND,
                        format!("method not found: {other}"),
                    )
                    .await?;
                }
                Ok(false)
            }
        }
    }

    async fn handle_initialize(&mut self, id: Option<Value>) -> Result<()> {
        if let Some(id) = id {
            let result = json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "serverInfo": {
                    "name": "ox",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": {
                    "promptCapabilities": {
                        "embeddedContext": true,
                        "image": true,
                        "audio": true,
                    },
                },
            });
            self.write_result(id, result).await?;
        }
        Ok(())
    }

    async fn handle_session_new(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        let parsed: SessionNewParams = match params {
            Some(value) => match serde_json::from_value(value) {
                Ok(parsed) => parsed,

                Err(err) => {
                    self.write_error(id, ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await?;
                    return Ok(());
                }
            },

            None => SessionNewParams::default(),
        };

        let session_id = format!("session-{}", self.next_session_id);
        self.next_session_id += 1;
        self.sessions.insert(
            session_id.clone(),
            SessionState {
                cwd: parsed.cwd,
                messages: Vec::new(),
            },
        );

        if let Some(id) = id {
            self.write_result(id, json!({ "sessionId": session_id }))
                .await?;
        }
        Ok(())
    }

    async fn handle_session_prompt(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<bool> {
        let Some(parsed) = self
            .parse_params::<SessionPromptParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(false);
        };

        let Some(session) = self.sessions.get(&parsed.session_id) else {
            self.write_error(
                id,
                ERR_INVALID_PARAMS,
                format!("unknown session `{}`", parsed.session_id),
            )
            .await?;
            return Ok(false);
        };

        let content = match parsed.prompt.into_content_blocks() {
            Ok(content) => content,

            Err(err) => {
                self.write_error(id, ERR_INVALID_PARAMS, err).await?;
                return Ok(false);
            }
        };

        let mut messages = session.messages.clone();
        messages.push(Message {
            role: Role::User,
            content,
        });
        let cwd = session.cwd.clone();

        let agent = match (self.factory)(cwd) {
            Ok(agent) => agent,

            Err(err) => {
                self.write_error(id, ERR_INTERNAL, format!("failed to create agent: {err}"))
                    .await?;
                return Ok(false);
            }
        };

        let cancel = CancellationToken::new();
        let stream = agent.run_with_cancel(messages, cancel.clone());
        let outcome = match self
            .drive_prompt_stream(&parsed.session_id, stream, cancel)
            .await?
        {
            PromptStreamOutcome::Completed(outcome) => outcome,

            PromptStreamOutcome::Error(err) => {
                self.write_error(id, ERR_INTERNAL, err).await?;
                return Ok(false);
            }
        };

        if let Some(updated) = outcome.final_messages
            && let Some(session) = self.sessions.get_mut(&parsed.session_id)
        {
            session.messages = updated;
        }

        if let Some(id) = id {
            self.write_result(id, json!({ "stopReason": outcome.stop_reason }))
                .await?;
        }
        if outcome.should_exit
            && let Some(sid) = outcome.shutdown_id
        {
            self.write_result(sid, json!({})).await?;
        }
        Ok(outcome.should_exit)
    }

    async fn drive_prompt_stream(
        &mut self,
        session_id: &str,
        mut stream: ox_core::agent::AgentEventStream,
        cancel: CancellationToken,
    ) -> Result<PromptStreamOutcome> {
        let mut stop_reason = "end_turn";
        let mut final_messages = None;
        let mut should_exit = false;
        let mut shutdown_id = None;

        loop {
            tokio::select! {
                event = stream.next() => {
                    let Some(event) = event else {
                        break;
                    };

                    match self.handle_agent_event(session_id, event).await? {
                        EventOutcome::Continue => {}

                        EventOutcome::Done { reason, messages } => {
                            stop_reason = reason;
                            final_messages = Some(messages);
                            break;
                        }

                        EventOutcome::Error(err) => {
                            return Ok(PromptStreamOutcome::Error(err));
                        }
                    }
                }

                line = self.lines.next_line() => {
                    let Some(line) = line? else {
                        cancel.cancel();
                        stop_reason = "cancelled";
                        break;
                    };

                    match self.handle_in_flight_line(&line, session_id).await? {
                        InFlightAction::Continue => {}

                        InFlightAction::Cancel => {
                            cancel.cancel();
                            stop_reason = "cancelled";
                            break;
                        }

                        InFlightAction::Shutdown(sid) => {
                            cancel.cancel();
                            shutdown_id = sid;
                            should_exit = true;
                            stop_reason = "cancelled";
                            break;
                        }
                    }
                }
            }
        }

        Ok(PromptStreamOutcome::Completed(PromptCompletion {
            stop_reason,
            final_messages,
            should_exit,
            shutdown_id,
        }))
    }

    async fn handle_in_flight_line(
        &mut self,
        line: &str,
        session_id: &str,
    ) -> Result<InFlightAction> {
        if line.trim().is_empty() {
            return Ok(InFlightAction::Continue);
        }

        let Some(req) = self.parse_request(line).await? else {
            return Ok(InFlightAction::Continue);
        };

        if req.method == "session/cancel" && is_cancel_for(req.params.as_ref(), session_id) {
            if let Some(cancel_id) = req.id {
                self.write_result(cancel_id, json!({})).await?;
            }
            return Ok(InFlightAction::Cancel);
        }

        if req.method == "shutdown" {
            return Ok(InFlightAction::Shutdown(req.id));
        }

        if req.id.is_some() {
            self.write_error(
                req.id,
                ERR_INVALID_REQUEST,
                format!("cannot handle `{}` while a prompt is in flight", req.method),
            )
            .await?;
        }

        Ok(InFlightAction::Continue)
    }

    async fn handle_session_cancel(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionCancelParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if !self.sessions.contains_key(&parsed.session_id) {
            self.write_error(
                id,
                ERR_INVALID_PARAMS,
                format!("unknown session `{}`", parsed.session_id),
            )
            .await?;
            return Ok(());
        }

        if let Some(id) = id {
            self.write_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn handle_agent_event(
        &mut self,
        session_id: &str,
        event: AgentEvent,
    ) -> Result<EventOutcome> {
        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    self.write_session_update(
                        session_id,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text },
                        }),
                    )
                    .await?;
                }
                Ok(EventOutcome::Continue)
            }

            AgentEvent::ThinkingDelta(text) => {
                if !text.is_empty() {
                    self.write_session_update(
                        session_id,
                        json!({
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": text },
                        }),
                    )
                    .await?;
                }
                Ok(EventOutcome::Continue)
            }

            AgentEvent::ToolCallStart {
                id: call_id,
                name,
                arguments,
            } => {
                self.write_session_update(
                    session_id,
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "title": name,
                        "status": "in_progress",
                        "rawInput": arguments,
                    }),
                )
                .await?;
                Ok(EventOutcome::Continue)
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                let status = if is_error { "failed" } else { "completed" };
                self.write_session_update(
                    session_id,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "title": name,
                        "status": status,
                        "rawOutput": content,
                    }),
                )
                .await?;
                Ok(EventOutcome::Continue)
            }

            AgentEvent::Done {
                reason, messages, ..
            } => Ok(EventOutcome::Done {
                reason: map_stop_reason(&reason),
                messages,
            }),

            AgentEvent::Error(err) => Ok(EventOutcome::Error(err)),

            AgentEvent::TurnUsage(_)
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::Compacted { .. } => Ok(EventOutcome::Continue),
        }
    }

    async fn parse_params<T: for<'de> Deserialize<'de>>(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<T>> {
        let Some(value) = params else {
            self.write_error(id.cloned(), ERR_INVALID_PARAMS, "missing params".to_owned())
                .await?;
            return Ok(None);
        };

        match serde_json::from_value(value) {
            Ok(parsed) => Ok(Some(parsed)),

            Err(err) => {
                self.write_error(
                    id.cloned(),
                    ERR_INVALID_PARAMS,
                    format!("invalid params: {err}"),
                )
                .await?;
                Ok(None)
            }
        }
    }

    async fn write_session_update(&mut self, session_id: &str, update: Value) -> Result<()> {
        let notification = RpcNotification::new(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": update,
            }),
        );
        ox_jsonrpc::write_message(&mut self.writer, &notification).await?;
        Ok(())
    }

    async fn write_result(&mut self, id: Value, result: Value) -> Result<()> {
        let response = RpcResponse::ok(id, result);
        ox_jsonrpc::write_message(&mut self.writer, &response).await?;
        Ok(())
    }

    async fn write_error(&mut self, id: Option<Value>, code: i64, message: String) -> Result<()> {
        let Some(id) =
            id.or_else(|| matches!(code, ERR_PARSE | ERR_INVALID_REQUEST).then_some(Value::Null))
        else {
            return Ok(());
        };
        let response = RpcResponse::err(id, RpcError::new(code, message));
        ox_jsonrpc::write_message(&mut self.writer, &response).await?;
        Ok(())
    }
}

enum InFlightAction {
    Continue,
    Cancel,
    Shutdown(Option<Value>),
}

enum EventOutcome {
    Continue,
    Done {
        reason: &'static str,
        messages: Vec<Message>,
    },
    Error(String),
}

struct PromptCompletion {
    stop_reason: &'static str,
    final_messages: Option<Vec<Message>>,
    should_exit: bool,
    shutdown_id: Option<Value>,
}

enum PromptStreamOutcome {
    Completed(PromptCompletion),
    Error(String),
}

fn map_stop_reason(reason: &AgentStopReason) -> &'static str {
    match reason {
        AgentStopReason::Completed(StopReason::MaxTokens) => "max_tokens",
        AgentStopReason::Completed(_) => "end_turn",
        AgentStopReason::MaxTurnsReached => "max_turn_requests",
    }
}

fn is_cancel_for(params: Option<&Value>, session_id: &str) -> bool {
    params
        .and_then(|value| serde_json::from_value::<SessionCancelParams>(value.clone()).ok())
        .is_some_and(|cancel| cancel.session_id == session_id)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionNewParams {
    cwd: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPromptParams {
    session_id: String,
    prompt: PromptInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCancelParams {
    session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PromptInput {
    Text(String),
    Blocks(Vec<PromptBlock>),
}

impl PromptInput {
    fn into_content_blocks(self) -> std::result::Result<Vec<ContentBlock>, String> {
        match self {
            Self::Text(text) => Ok(vec![ContentBlock::Text { text }]),

            Self::Blocks(blocks) => blocks
                .into_iter()
                .map(PromptBlock::into_content_block)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PromptBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: EmbeddedResource,
    },
    ResourceLink {
        uri: String,
        #[serde(rename = "mimeType")]
        mime_type: Option<String>,
        name: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmbeddedResource {
    uri: String,
    mime_type: Option<String>,
    text: Option<String>,
    blob: Option<String>,
}

impl PromptBlock {
    fn into_content_block(self) -> std::result::Result<ContentBlock, String> {
        match self {
            Self::Text { text } => Ok(ContentBlock::Text { text }),

            Self::Image { data, mime_type } | Self::Audio { data, mime_type } => {
                Ok(ContentBlock::Attachment {
                    media_type: mime_type,
                    filename: None,
                    source: AttachmentSource::Base64 { data },
                })
            }

            Self::Resource { resource } => match (resource.text, resource.blob) {
                (Some(text), None) => Ok(ContentBlock::Text { text }),

                (None, Some(blob)) => Ok(ContentBlock::Attachment {
                    media_type: resource
                        .mime_type
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                    filename: filename_from_uri(&resource.uri),
                    source: AttachmentSource::Base64 { data: blob },
                }),

                _ => {
                    Err("embedded resource must provide exactly one of `text` or `blob`".to_owned())
                }
            },

            Self::ResourceLink {
                uri,
                mime_type,
                name,
            } => {
                let path = parse_file_uri(&uri)?;
                let mut block =
                    load_attachment_from_path(&path, AttachmentsConfig::default().max_bytes)
                        .map_err(|err| err.to_string())?;
                if let ContentBlock::Attachment {
                    media_type,
                    filename,
                    ..
                } = &mut block
                {
                    if let Some(mt) = mime_type {
                        *media_type = mt;
                    }
                    if let Some(n) = name {
                        *filename = Some(n);
                    }
                }
                Ok(block)
            }
        }
    }
}

fn parse_file_uri(uri: &str) -> std::result::Result<PathBuf, String> {
    let Some(rest) = uri.strip_prefix("file://") else {
        return Err(format!(
            "unsupported resource_link URI `{uri}`: only file:// URIs are supported"
        ));
    };
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') {
        return Err(format!(
            "unsupported resource_link URI `{uri}`: only local file:// URIs are supported"
        ));
    }
    let decoded = percent_decode_uri(path_part)
        .ok_or_else(|| format!("invalid percent-encoding in URI `{uri}`"))?;
    if decoded.is_empty() {
        return Err(format!("empty file path in URI `{uri}`"));
    }
    Ok(PathBuf::from(decoded))
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim_end_matches('/');
    let segment = trimmed.split('/').next_back()?;
    if segment.is_empty() {
        return None;
    }
    percent_decode_uri(segment).or_else(|| Some(segment.to_owned()))
}

fn percent_decode_uri(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use anyhow::{Result, anyhow};
    use async_trait::async_trait;
    use futures_util::stream;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{AsyncWriteExt as _, BufReader, duplex};

    use ox_core::agent::{Agent, AgentConfig};
    use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
    use ox_core::test_support::ScriptedWire;
    use ox_core::tools::{ToolContext, ToolRegistry};

    use super::*;

    type TurnOutcome = std::result::Result<Vec<ResponseEvent>, ClientError>;

    fn scripted_wire(turns: Vec<TurnOutcome>) -> Arc<ScriptedWire> {
        Arc::new(ScriptedWire::new(
            turns
                .into_iter()
                .map(|turn| turn.map(|events| events.into_iter().map(Ok).collect()))
                .collect(),
        ))
    }

    struct BlockingWire;

    #[async_trait]
    impl Wire for BlockingWire {
        async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
            let pending = stream::pending();
            Ok(Box::pin(pending))
        }
    }

    fn make_agent(wire: Arc<dyn Wire>, cwd: PathBuf) -> Agent {
        Agent::new(
            wire,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(cwd),
            AgentConfig::new("gemini-4-neon"),
        )
    }

    async fn read_json_line(
        lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    ) -> Result<Value> {
        let line = lines
            .next_line()
            .await?
            .ok_or_else(|| anyhow!("unexpected EOF from server"))?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn send_json_line(writer: &mut tokio::io::DuplexStream, value: &Value) -> Result<()> {
        let encoded = serde_json::to_string(value)?;
        writer.write_all(encoded.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    #[tokio::test]
    async fn initialize_session_prompt_and_shutdown_over_duplex() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let wire = scripted_wire(vec![Ok(vec![
            ResponseEvent::ReasoningDelta {
                text: "plan".to_owned(),
                signature: None,
            },
            ResponseEvent::TextDelta("hello ".to_owned()),
            ResponseEvent::TextDelta("world".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]);

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::clone(&wire) as Arc<dyn Wire>,
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        )
        .await?;
        let init = read_json_line(&mut lines).await?;
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "ox");

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
        )
        .await?;
        let created = read_json_line(&mut lines).await?;
        assert_eq!(created["result"]["sessionId"], "session-1");

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": {
                    "sessionId": "session-1",
                    "prompt": [{ "type": "text", "text": "say hi" }],
                },
            }),
        )
        .await?;

        let thought = read_json_line(&mut lines).await?;
        assert_eq!(thought["method"], "session/update");
        assert_eq!(
            thought["params"]["update"]["sessionUpdate"],
            "agent_thought_chunk"
        );
        assert_eq!(thought["params"]["update"]["content"]["text"], "plan");

        let chunk1 = read_json_line(&mut lines).await?;
        assert_eq!(
            chunk1["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(chunk1["params"]["update"]["content"]["text"], "hello ");

        let chunk2 = read_json_line(&mut lines).await?;
        assert_eq!(chunk2["params"]["update"]["content"]["text"], "world");

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 3);
        assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }),
        )
        .await?;
        let shutdown = read_json_line(&mut lines).await?;
        assert_eq!(shutdown["id"], 4);
        assert_eq!(shutdown["result"], json!({}));

        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn streams_tool_call_and_tool_result_updates() -> Result<()> {
        let dir = TempDir::new()?;
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello from disk\n")?;
        let default_cwd = dir.path().to_path_buf();

        let wire = scripted_wire(vec![
            Ok(vec![
                ResponseEvent::ToolCall {
                    id: "call_1".to_owned(),
                    name: "read".to_owned(),
                    arguments: json!({ "path": "note.txt" }),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ]),
            Ok(vec![
                ResponseEvent::TextDelta("read it".to_owned()),
                ResponseEvent::Done(StopReason::MaxTokens),
            ]),
        ]);

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::clone(&wire) as Arc<dyn Wire>,
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }),
        )
        .await?;
        let _created = read_json_line(&mut lines).await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "read note.txt" },
            }),
        )
        .await?;

        let start = read_json_line(&mut lines).await?;
        assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(start["params"]["update"]["toolCallId"], "call_1");
        assert_eq!(start["params"]["update"]["status"], "in_progress");

        let result = read_json_line(&mut lines).await?;
        assert_eq!(
            result["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(result["params"]["update"]["status"], "completed");

        let text = read_json_line(&mut lines).await?;
        assert_eq!(text["params"]["update"]["content"]["text"], "read it");

        let done = read_json_line(&mut lines).await?;
        assert_eq!(done["result"]["stopReason"], "max_tokens");

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn session_cancel_aborts_in_flight_prompt() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::new(BlockingWire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }),
        )
        .await?;
        let _created = read_json_line(&mut lines).await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hang" },
            }),
        )
        .await?;
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }),
        )
        .await?;

        let cancel_resp = read_json_line(&mut lines).await?;
        assert_eq!(cancel_resp["id"], 3);
        assert_eq!(cancel_resp["result"], json!({}));

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn handles_jsonrpc_and_agent_errors() -> Result<()> {
        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, |_cwd| Err(anyhow!("boom"))).await
        });

        let mut lines = BufReader::new(client_rx).lines();

        // Parse error
        client_tx.write_all(b"not json\n\n").await?;
        client_tx.flush().await?;
        let parse_err = read_json_line(&mut lines).await?;
        assert_eq!(parse_err["error"]["code"], ERR_PARSE);

        // Invalid jsonrpc version
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "1.0", "id": 1, "method": "initialize" }),
        )
        .await?;
        let ver_err = read_json_line(&mut lines).await?;
        assert_eq!(ver_err["error"]["code"], ERR_INVALID_REQUEST);

        // Unknown method
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "unknown/method" }),
        )
        .await?;
        let method_err = read_json_line(&mut lines).await?;
        assert_eq!(method_err["error"]["code"], ERR_METHOD_NOT_FOUND);

        // Unknown session on cancel
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "missing" },
            }),
        )
        .await?;
        let cancel_err = read_json_line(&mut lines).await?;
        assert_eq!(cancel_err["error"]["code"], ERR_INVALID_PARAMS);

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 4, "method": "session/new" }),
        )
        .await?;
        let _created = read_json_line(&mut lines).await?;

        // Idle cancel succeeds.
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }),
        )
        .await?;
        let idle_cancel = read_json_line(&mut lines).await?;
        assert_eq!(idle_cancel["result"], json!({}));

        // Factory error becomes internal error.
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hi" },
            }),
        )
        .await?;
        let internal_err = read_json_line(&mut lines).await?;
        assert_eq!(internal_err["error"]["code"], ERR_INTERNAL);

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_params_and_unknown_sessions() -> Result<()> {
        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, |_cwd| Err(anyhow!("unused"))).await
        });

        let mut lines = BufReader::new(client_rx).lines();

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": "bad" }),
        )
        .await?;
        assert_eq!(
            read_json_line(&mut lines).await?["error"]["code"],
            ERR_INVALID_PARAMS
        );

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt" }),
        )
        .await?;
        assert_eq!(
            read_json_line(&mut lines).await?["error"]["code"],
            ERR_INVALID_PARAMS
        );

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": { "wrong": true },
            }),
        )
        .await?;
        assert_eq!(
            read_json_line(&mut lines).await?["error"]["code"],
            ERR_INVALID_PARAMS
        );

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/prompt",
                "params": { "sessionId": "missing", "prompt": "hi" },
            }),
        )
        .await?;
        assert_eq!(
            read_json_line(&mut lines).await?["error"]["code"],
            ERR_INVALID_PARAMS
        );

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn suppresses_errors_for_notifications_and_handles_mid_prompt_shutdown() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::new(BlockingWire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();

        // Notification with invalid params (no `id`) must not emit an error response.
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "method": "session/prompt", "params": { "wrong": true } }),
        )
        .await?;

        // Next valid request should be the very first response on the stream.
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }),
        )
        .await?;
        let new_resp = read_json_line(&mut lines).await?;
        assert_eq!(new_resp["id"], 1);
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        // Start a hanging prompt, then send `shutdown` mid-prompt.
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": "hang" },
            }),
        )
        .await?;
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" }),
        )
        .await?;

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        let shutdown_resp = read_json_line(&mut lines).await?;
        assert_eq!(shutdown_resp["id"], 3);
        assert_eq!(shutdown_resp["result"], json!({}));

        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn in_flight_prompt_rejects_invalid_version_and_unsupported_concurrent_requests()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default_cwd = dir.path().to_path_buf();

        let (mut client_tx, server_rx) = tokio::io::duplex(16 * 1024);
        let (server_tx, client_rx) = tokio::io::duplex(16 * 1024);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::new(BlockingWire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }),
        )
        .await?;
        let new_resp = read_json_line(&mut lines).await?;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": "hang" },
            }),
        )
        .await?;

        // Invalid jsonrpc version while a prompt is in flight.
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "1.0", "id": 3, "method": "session/cancel", "params": { "sessionId": session_id } }),
        )
        .await?;
        let version_err = read_json_line(&mut lines).await?;
        assert_eq!(version_err["id"], 3);
        assert_eq!(version_err["error"]["code"], ERR_INVALID_REQUEST);

        // Unsupported concurrent request while a prompt is in flight.
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 4, "method": "session/new", "params": {} }),
        )
        .await?;
        let concurrent_err = read_json_line(&mut lines).await?;
        assert_eq!(concurrent_err["id"], 4);
        assert_eq!(concurrent_err["error"]["code"], ERR_INVALID_REQUEST);

        // Cancel the in-flight prompt and shut down cleanly.
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 5, "method": "session/cancel", "params": { "sessionId": session_id } }),
        )
        .await?;
        let cancel_resp = read_json_line(&mut lines).await?;
        assert_eq!(cancel_resp["id"], 5);
        assert_eq!(cancel_resp["result"], json!({}));

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown" }),
        )
        .await?;
        let shutdown_resp = read_json_line(&mut lines).await?;
        assert_eq!(shutdown_resp["id"], 6);

        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn prompt_agent_error_emits_internal_error() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let wire = scripted_wire(vec![Err(ClientError::StreamParse(
            "upstream boom".to_owned(),
        ))]);

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::clone(&wire) as Arc<dyn Wire>,
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }),
        )
        .await?;
        _ = read_json_line(&mut lines).await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "fail" },
            }),
        )
        .await?;
        let err_resp = read_json_line(&mut lines).await?;
        assert_eq!(err_resp["id"], 2);
        assert_eq!(err_resp["error"]["code"], ERR_INTERNAL);

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "wrong": true },
            }),
        )
        .await?;
        let cancel_err = read_json_line(&mut lines).await?;
        assert_eq!(cancel_err["id"], 3);
        assert_eq!(cancel_err["error"]["code"], ERR_INVALID_PARAMS);

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn stdin_eof_mid_prompt_cancels_and_ignores_in_flight_blank_lines() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::new(BlockingWire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }),
        )
        .await?;
        _ = read_json_line(&mut lines).await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hang" },
            }),
        )
        .await?;

        client_tx.write_all(b"\n").await?;
        client_tx.flush().await?;
        drop(client_tx);

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        server_task.await??;
        Ok(())
    }

    struct DropNotifier(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropNotifier {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                _ = tx.send(());
            }
        }
    }

    struct BlockingTool {
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        dropped: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl ox_core::tools::Tool for BlockingTool {
        fn spec(&self) -> ox_core::message::ToolSpec {
            ox_core::message::ToolSpec {
                name: "block_forever".into(),
                description: "Blocks until cancelled.".into(),
                input_schema: json!({ "type": "object" }),
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
        ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
            if let Some(tx) = self.started.lock().unwrap().take() {
                _ = tx.send(());
            }
            let _guard = DropNotifier(self.dropped.lock().unwrap().take());
            std::future::pending::<()>().await;
            Ok(ox_core::tools::ToolOutput::ok("unreachable"))
        }
    }

    #[tokio::test]
    async fn session_cancel_cancels_in_flight_tool_execution() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let tool: Arc<dyn ox_core::tools::Tool> = Arc::new(BlockingTool {
            started: std::sync::Mutex::new(Some(started_tx)),
            dropped: std::sync::Mutex::new(Some(dropped_tx)),
        });

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                let wire = scripted_wire(vec![Ok(vec![
                    ResponseEvent::ToolCall {
                        id: "call_1".into(),
                        name: "block_forever".into(),
                        arguments: json!({}),
                        thought_signature: None,
                    },
                    ResponseEvent::Done(StopReason::ToolUse),
                ])]);
                let mut tools = ToolRegistry::new();
                tools.register(Arc::clone(&tool));
                let tool_ctx = ToolContext::new(cwd.unwrap_or_else(|| default_cwd.clone()));
                Ok(Agent::new(
                    wire,
                    Arc::new(tools),
                    tool_ctx,
                    AgentConfig::new("mock-model"),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }),
        )
        .await?;
        _ = read_json_line(&mut lines).await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "run tool" },
            }),
        )
        .await?;

        let tool_update = read_json_line(&mut lines).await?;
        assert_eq!(
            tool_update["params"]["update"]["sessionUpdate"],
            "tool_call"
        );
        started_rx.await?;

        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }),
        )
        .await?;

        let cancel_resp = read_json_line(&mut lines).await?;
        assert_eq!(cancel_resp["id"], 3);

        let prompt_resp = read_json_line(&mut lines).await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx).await??;

        drop(client_tx);
        server_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn multimodal_prompt_blocks_convert_and_reject_invalid_inputs() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let png_path = dir.path().join("chart.png");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\nfake")?;

        let wire = scripted_wire(vec![Ok(vec![
            ResponseEvent::TextDelta("seen".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]);
        let wire_for_server = Arc::clone(&wire);

        let (mut client_tx, server_rx) = duplex(8192);
        let (server_tx, client_rx) = duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, move |cwd| {
                Ok(make_agent(
                    Arc::clone(&wire_for_server) as Arc<dyn Wire>,
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
            .await
        });

        let mut lines = BufReader::new(client_rx).lines();
        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        )
        .await?;
        let init = read_json_line(&mut lines).await?;
        let caps = &init["result"]["capabilities"]["promptCapabilities"];
        assert_eq!(caps["embeddedContext"], true);
        assert_eq!(caps["image"], true);
        assert_eq!(caps["audio"], true);

        send_json_line(
            &mut client_tx,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
        )
        .await?;
        _ = read_json_line(&mut lines).await?;

        // Invalid embedded resource, non-file://, and remote-host resource_link return
        // ERR_INVALID_PARAMS.
        for (id, block) in [
            (
                3,
                json!({ "type": "resource", "resource": { "uri": "file:///a.txt" } }),
            ),
            (
                4,
                json!({ "type": "resource_link", "uri": "https://example.com/a.png" }),
            ),
            (
                5,
                json!({ "type": "resource_link", "uri": "file://remotehost/a.png" }),
            ),
        ] {
            send_json_line(
                &mut client_tx,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/prompt",
                    "params": { "sessionId": "session-1", "prompt": [block] },
                }),
            )
            .await?;
            let err_resp = read_json_line(&mut lines).await?;
            assert_eq!(err_resp["error"]["code"], ERR_INVALID_PARAMS);
        }

        // Valid multimodal prompt with all five block kinds succeeds with clean history.
        let file_uri = format!("file://{}", png_path.display());
        send_json_line(
            &mut client_tx,
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "session/prompt",
                "params": {
                    "sessionId": "session-1",
                    "prompt": [
                        { "type": "text", "text": "inspect" },
                        { "type": "image", "data": "aW1n", "mimeType": "image/png" },
                        { "type": "audio", "data": "YXVk", "mimeType": "audio/wav" },
                        { "type": "resource", "resource": { "uri": "file:///note.md", "text": "ctx" } },
                        { "type": "resource", "resource": { "uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "cGRm" } },
                        { "type": "resource_link", "uri": file_uri },
                    ],
                },
            }),
        )
        .await?;
        let _chunk = read_json_line(&mut lines).await?;
        let ok_resp = read_json_line(&mut lines).await?;
        assert_eq!(ok_resp["id"], 6);
        assert_eq!(ok_resp["result"]["stopReason"], "end_turn");

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].messages.len(), 1);
        assert_eq!(recorded[0].messages[0].content.len(), 6);

        drop(client_tx);
        server_task.await??;
        Ok(())
    }
}
