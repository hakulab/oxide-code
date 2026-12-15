use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use futures_util::StreamExt as _;
use ox_core::agent::{AgentEvent, AgentStopReason, CancellationToken, RunOptions};
use ox_core::client::StopReason;
use ox_core::message::{Message, Role};
use ox_jsonrpc::{
    Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

use crate::AcpSession;
use crate::prompt::PromptInput;

const ACP_PROTOCOL_VERSION: u32 = 1;

pub(crate) async fn serve_stdio<R, W, F>(
    reader: R,
    writer: W,
    attachment_max_bytes: usize,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<AcpSession>,
{
    let mut server = Server {
        reader: BufReader::new(reader),
        line_buf: Vec::new(),
        writer,
        attachment_max_bytes,
        factory,
        sessions: HashMap::new(),
        next_session_id: 1,
    };
    server.run().await
}

struct SessionState {
    session: AcpSession,
    messages: Vec<Message>,
}

struct Server<R, W, F> {
    reader: BufReader<R>,
    line_buf: Vec<u8>,
    writer: W,
    attachment_max_bytes: usize,
    factory: F,
    sessions: HashMap<String, SessionState>,
    next_session_id: u64,
}

impl<R, W, F> Server<R, W, F>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<AcpSession>,
{
    async fn run(&mut self) -> Result<()> {
        while let Some(line) =
            ox_jsonrpc::read_line_into(&mut self.reader, &mut self.line_buf).await?
        {
            if self.handle_line(&line).await? {
                break;
            }
        }
        Ok(())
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
                self.handle_shutdown(req.id).await?;
                Ok(true)
            }

            other => {
                self.write_error(req.id, RpcError::method_not_found(other))
                    .await?;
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
        let parsed: SessionNewParams =
            match ox_jsonrpc::parse_optional_params("session/new", params.unwrap_or(Value::Null)) {
                Ok(parsed) => parsed,

                Err(err) => {
                    self.write_error(id, err).await?;
                    return Ok(());
                }
            };

        let mut session = match (self.factory)(parsed.cwd) {
            Ok(session) => session,

            Err(err) => {
                self.write_error(
                    id,
                    RpcError::internal_error(format!("failed to create agent: {err}")),
                )
                .await?;
                return Ok(());
            }
        };

        let session_id = format!("session-{}", self.next_session_id);
        self.next_session_id += 1;
        session.agent_mut().set_session_id(&session_id);
        self.sessions.insert(
            session_id.clone(),
            SessionState {
                session,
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
        let Some((session_id, messages)) = self.prepare_prompt_turn(id.as_ref(), params).await?
        else {
            return Ok(false);
        };

        let cancel = CancellationToken::new();
        let stream = {
            let state = self
                .sessions
                .get_mut(&session_id)
                .expect("session verified by prepare_prompt_turn");
            state.session.activate();
            state
                .session
                .agent()
                .run(messages, RunOptions::default().with_cancel(cancel.clone()))
        };

        match self
            .drive_prompt_stream(&session_id, stream, cancel)
            .await?
        {
            PromptOutcome::Error(err) => {
                self.write_error(id, RpcError::internal_error(err)).await?;
                Ok(false)
            }

            PromptOutcome::Done {
                stop_reason,
                final_messages,
                control,
            } => {
                if let Some(updated) = final_messages
                    && let Some(session) = self.sessions.get_mut(&session_id)
                {
                    session.messages = updated;
                }

                if let Some(id) = id {
                    self.write_result(id, json!({ "stopReason": stop_reason }))
                        .await?;
                }

                match control {
                    LoopControl::Continue => Ok(false),

                    LoopControl::Shutdown(shutdown_id) => {
                        if let Some(sid) = shutdown_id {
                            self.write_result(sid, json!({})).await?;
                        }
                        Ok(true)
                    }
                }
            }
        }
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
                RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
            )
            .await?;
            return Ok(());
        }

        if let Some(id) = id {
            self.write_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn handle_shutdown(&mut self, id: Option<Value>) -> Result<()> {
        if let Some(id) = id {
            self.write_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn prepare_prompt_turn(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<(String, Vec<Message>)>> {
        let Some(parsed) = self.parse_params::<SessionPromptParams>(id, params).await? else {
            return Ok(None);
        };

        let Some(session) = self.sessions.get(&parsed.session_id) else {
            self.write_error(
                id.cloned(),
                RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
            )
            .await?;
            return Ok(None);
        };

        let content = match parsed.prompt.into_content_blocks(self.attachment_max_bytes) {
            Ok(content) => content,

            Err(err) => {
                self.write_error(id.cloned(), RpcError::invalid_params(err))
                    .await?;
                return Ok(None);
            }
        };

        let mut messages = session.messages.clone();
        messages.push(Message {
            role: Role::User,
            content,
        });

        Ok(Some((parsed.session_id, messages)))
    }

    async fn drive_prompt_stream(
        &mut self,
        session_id: &str,
        mut stream: ox_core::agent::AgentEventStream,
        cancel: CancellationToken,
    ) -> Result<PromptOutcome> {
        loop {
            tokio::select! {
                event = stream.next() => {
                    let Some(event) = event else {
                        return Ok(PromptOutcome::Done {
                            stop_reason: "end_turn",
                            final_messages: None,
                            control: LoopControl::Continue,
                        });
                    };

                    match event {
                        AgentEvent::Done { reason, messages, .. } => {
                            return Ok(PromptOutcome::Done {
                                stop_reason: map_stop_reason(&reason),
                                final_messages: Some(messages),
                                control: LoopControl::Continue,
                            });
                        }

                        AgentEvent::Error(err) => return Ok(PromptOutcome::Error(err)),

                        other => self.write_agent_update(session_id, other).await?,
                    }
                }

                line = ox_jsonrpc::read_line_into(&mut self.reader, &mut self.line_buf) => {
                    let Some(line) = line? else {
                        cancel.cancel();
                        return Ok(PromptOutcome::Done {
                            stop_reason: "cancelled",
                            final_messages: None,
                            control: LoopControl::Continue,
                        });
                    };

                    match self.handle_in_flight_line(&line, session_id).await? {
                        InFlightAction::Continue => {}

                        InFlightAction::Cancel => {
                            cancel.cancel();
                            return Ok(PromptOutcome::Done {
                                stop_reason: "cancelled",
                                final_messages: None,
                                control: LoopControl::Continue,
                            });
                        }

                        InFlightAction::Shutdown(sid) => {
                            cancel.cancel();
                            return Ok(PromptOutcome::Done {
                                stop_reason: "cancelled",
                                final_messages: None,
                                control: LoopControl::Shutdown(sid),
                            });
                        }
                    }
                }
            }
        }
    }

    async fn write_agent_update(&mut self, session_id: &str, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::TextDelta(text) => {
                self.write_text_chunk(session_id, "agent_message_chunk", &text)
                    .await
            }

            AgentEvent::ThinkingDelta(text) => {
                self.write_text_chunk(session_id, "agent_thought_chunk", &text)
                    .await
            }

            AgentEvent::ToolCallStart {
                id: call_id,
                name,
                arguments,
                ..
            } => {
                self.write_tool_call_start(session_id, &call_id, &name, arguments)
                    .await
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
                ..
            } => {
                self.write_tool_call_result(session_id, &call_id, &name, &content, is_error)
                    .await
            }

            AgentEvent::TurnUsage(_)
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::Done { .. }
            | AgentEvent::Error(_) => Ok(()),
        }
    }

    async fn handle_in_flight_line(
        &mut self,
        line: &str,
        session_id: &str,
    ) -> Result<InFlightAction> {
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

        self.write_error(
            req.id,
            RpcError::invalid_request(format!(
                "cannot handle `{}` while a prompt is in flight",
                req.method
            )),
        )
        .await?;

        Ok(InFlightAction::Continue)
    }

    async fn parse_request(&mut self, line: &str) -> Result<Option<RpcRequest>> {
        match ox_jsonrpc::parse_request(line) {
            Ok(req) => Ok(Some(req)),

            Err(err_resp) => {
                ox_jsonrpc::write_message(&mut self.writer, &err_resp).await?;
                Ok(None)
            }
        }
    }

    async fn parse_params<T: DeserializeOwned>(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<T>> {
        let Some(value) = params else {
            self.write_error(id.cloned(), RpcError::invalid_params("missing params"))
                .await?;
            return Ok(None);
        };

        match serde_json::from_value(value) {
            Ok(parsed) => Ok(Some(parsed)),

            Err(err) => {
                self.write_error(
                    id.cloned(),
                    RpcError::invalid_params(format!("invalid params: {err}")),
                )
                .await?;
                Ok(None)
            }
        }
    }

    async fn write_text_chunk(
        &mut self,
        session_id: &str,
        session_update: &str,
        text: &str,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.write_session_update(
            session_id,
            json!({
                "sessionUpdate": session_update,
                "content": { "type": "text", "text": text },
            }),
        )
        .await
    }

    async fn write_tool_call_start(
        &mut self,
        session_id: &str,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> Result<()> {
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
        .await
    }

    async fn write_tool_call_result(
        &mut self,
        session_id: &str,
        call_id: &str,
        name: &str,
        content: &str,
        is_error: bool,
    ) -> Result<()> {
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
        .await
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

    async fn write_error(&mut self, id: Option<Value>, error: RpcError) -> Result<()> {
        let Some(id) = id else {
            return Ok(());
        };
        let response = RpcResponse::err(id, error);
        ox_jsonrpc::write_message(&mut self.writer, &response).await?;
        Ok(())
    }
}

enum InFlightAction {
    Continue,
    Cancel,
    Shutdown(Option<Value>),
}

enum LoopControl {
    Continue,
    Shutdown(Option<Value>),
}

enum PromptOutcome {
    Done {
        stop_reason: &'static str,
        final_messages: Option<Vec<Message>>,
        control: LoopControl,
    },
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
        .and_then(|v| v.get("sessionId"))
        .and_then(Value::as_str)
        == Some(session_id)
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
