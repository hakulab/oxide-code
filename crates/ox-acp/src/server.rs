//! ACP JSON-RPC 2.0 stdio server loop, request router, and session lifecycle management.

mod protocol;
mod replay;
mod sessions;
mod turns;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::future::join_all;
use ox_core::agent::CancellationToken;
use ox_core::hooks::PermissionDecision;
use ox_core::message::Message;
use ox_core::permissions::PermissionDecisionScope;
use ox_core::plugin::PluginLifecycleEvent;
use ox_core::session::{SessionLease, SessionStore};
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, LineReader, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use self::protocol::InitializeParams;
use crate::session_worker::{
    ClientSessionCapabilities, PendingPermissionRegistry, SessionCommand, SessionHandle,
};
use crate::writer::{OutboundWriter, run_writer_loop};
use crate::{AcpServerConfig, AcpSession, AcpSessionRequest};

const ACP_PROTOCOL_VERSION: u32 = 1;
const CANCEL_REQUEST_UNDERSCORE_METHOD: &str = "$/cancel_request";
const DEFAULT_ACP_SESSION_TITLE: &str = "ACP session";
const DEFAULT_SESSION_LIST_PAGE_SIZE: usize = 50;

pub(crate) async fn serve_stdio<R, W, F, Fut>(
    reader: R,
    writer: W,
    config: AcpServerConfig,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    let (outbound, out_rx, output_closed) = OutboundWriter::channel();
    let server = Server {
        reader: LineReader::new(reader),
        writer: outbound,
        output_closed: output_closed.clone(),
        attachment_max_bytes: config.attachment_max_bytes,
        session_store: config.session_store,
        plugin_lifecycle_rx: config.plugin_lifecycle_rx,
        factory,
        sessions: HashMap::new(),
        closing_tasks: HashMap::new(),
        permissions: Arc::new(PendingPermissionRegistry::new()),
        client_session_caps: ClientSessionCapabilities::default(),
    };
    let (server_res, writer_res) =
        tokio::join!(server.run(), run_writer_loop(writer, out_rx, output_closed),);
    server_res?;
    writer_res
}

enum DispatchOutcome {
    Continue,
    Shutdown(Option<Value>),
}

struct SessionRegistration {
    session_id: String,
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: mpsc::UnboundedReceiver<crate::permissions::PendingAcpPermission>,
    needs_title_update: bool,
    session_lease: Option<SessionLease>,
}

struct Server<R, F> {
    pub(super) reader: LineReader<R>,
    pub(super) writer: OutboundWriter,
    pub(super) output_closed: CancellationToken,
    pub(super) attachment_max_bytes: usize,
    pub(super) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(super) plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    pub(super) factory: F,
    pub(super) sessions: HashMap<String, SessionHandle>,
    pub(super) closing_tasks: HashMap<String, Vec<JoinHandle<()>>>,
    pub(super) permissions: Arc<PendingPermissionRegistry>,
    pub(super) client_session_caps: ClientSessionCapabilities,
}

impl<R, F, Fut> Server<R, F>
where
    R: AsyncRead + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    async fn run(mut self) -> Result<()> {
        let mut shutdown_id = None;
        let loop_res = self.run_loop(&mut shutdown_id).await;
        let shutdown_res = self.shutdown_all(shutdown_id).await;
        drop(self);
        loop_res?;
        shutdown_res
    }

    async fn run_loop(&mut self, shutdown_id: &mut Option<Value>) -> Result<()> {
        loop {
            let line = tokio::select! {
                biased;
                () = self.output_closed.cancelled() => break,
                event = recv_plugin_lifecycle(&mut self.plugin_lifecycle_rx) => {
                    match event {
                        Some(PluginLifecycleEvent::Restarted { .. }) => {
                            for handle in self.sessions.values() {
                                _ = handle.cmd_tx.send(SessionCommand::RefreshCommands);
                            }
                        }
                        Some(_) => {}
                        None => {
                            self.plugin_lifecycle_rx = None;
                        }
                    }
                    continue;
                }
                line = self.reader.read_line() => match line? {
                    Some(line) => line,
                    None => break,
                },
            };
            match self.handle_line(&line).await? {
                DispatchOutcome::Continue => {
                    if self.output_closed.is_cancelled() {
                        break;
                    }
                }
                DispatchOutcome::Shutdown(id) => {
                    *shutdown_id = id;
                    break;
                }
            }
        }
        Ok(())
    }

    async fn shutdown_all(&mut self, shutdown_id: Option<Value>) -> Result<()> {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        for (_, handle) in self.sessions.drain() {
            _ = handle.cmd_tx.send(SessionCommand::Shutdown);
            handles.push(handle.join);
        }
        for (_, mut closing) in self.closing_tasks.drain() {
            handles.append(&mut closing);
        }
        _ = join_all(handles).await;

        if let Some(id) = shutdown_id {
            _ = self.writer.send_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn handle_line(&mut self, line: &str) -> Result<DispatchOutcome> {
        if ox_jsonrpc::is_response_frame(line) {
            self.handle_permission_response(line);
            return Ok(DispatchOutcome::Continue);
        }

        let Some(req) = self.parse_request(line).await? else {
            return Ok(DispatchOutcome::Continue);
        };

        match req.method.as_str() {
            "initialize" => {
                self.handle_initialize(req.id, req.params).await?;
            }

            "session/new" => {
                self.handle_session_new(req.id, req.params).await?;
            }

            "session/list" => {
                self.handle_session_list(req.id, req.params).await?;
            }

            "session/load" => {
                self.handle_session_load(req.id, req.params).await?;
            }

            "session/resume" => {
                self.handle_session_resume(req.id, req.params).await?;
            }

            "session/fork" => {
                self.handle_session_fork(req.id, req.params).await?;
            }

            "session/close" => {
                self.handle_session_close(req.id, req.params).await?;
            }

            "session/set_mode" => {
                self.handle_session_set_mode(req.id, req.params).await?;
            }

            "session/set_config_option" => {
                self.handle_session_set_config_option(req.id, req.params)
                    .await?;
            }

            "session/prompt" => {
                self.handle_session_prompt(req.id, req.params).await?;
            }

            "_session/steering" => {
                self.handle_session_steering(req.id, req.params).await?;
            }

            "session/cancel" => {
                self.handle_session_cancel(req.id, req.params).await?;
            }

            CANCEL_REQUEST_UNDERSCORE_METHOD | CANCEL_REQUEST_METHOD => {
                self.handle_cancel_request(&req.method, req.id, req.params)
                    .await?;
            }

            "shutdown" => {
                return Ok(DispatchOutcome::Shutdown(req.id));
            }

            other => {
                _ = self
                    .writer
                    .send_error(req.id, RpcError::method_not_found(other))
                    .await?;
            }
        }
        Ok(DispatchOutcome::Continue)
    }

    fn handle_permission_response(&self, line: &str) {
        match serde_json::from_str::<RpcResponse>(line) {
            Ok(resp) => {
                if let Some(id_str) = resp.id.as_str()
                    && let Some(pending) = self.permissions.take(id_str)
                {
                    let (decision, scope) = parse_permission_decision(&resp, |option_id| {
                        pending.offers_option(option_id)
                    });
                    if scope == PermissionDecisionScope::Session {
                        pending.record_session_decision(decision);
                    }
                    pending.respond(decision);
                } else {
                    tracing::debug!(id = %resp.id, "ignoring unmatched JSON-RPC response");
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "ignoring malformed JSON-RPC response frame");
            }
        }
    }

    async fn handle_initialize(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        if let Some(raw_params) = params
            && !raw_params.is_null()
            && let Ok(parsed) = serde_json::from_value::<InitializeParams>(raw_params)
            && let Some(caps) = parsed.client_capabilities
            && let Some(session) = caps.session
        {
            self.client_session_caps = ClientSessionCapabilities {
                compaction: session.compaction.unwrap_or(false),
                notices: session.notices.unwrap_or(false),
            };
        }

        if let Some(id) = id {
            let session_capabilities = if self.session_store.is_some() {
                json!({
                    "list": {},
                    "resume": {},
                    "fork": {},
                    "close": {},
                })
            } else {
                json!({
                    "close": {},
                })
            };
            let result = json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "agentInfo": {
                    "name": "ox",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "agentCapabilities": {
                    "loadSession": self.session_store.is_some(),
                    "sessionCapabilities": session_capabilities,
                    "promptCapabilities": {
                        "embeddedContext": true,
                        "image": true,
                        "audio": true,
                    },
                    "_meta": {
                        "steering": true,
                    },
                },
                "authMethods": [],
            });
            _ = self.writer.send_result(id, result).await?;
        }
        Ok(())
    }

    async fn parse_request(&mut self, line: &str) -> Result<Option<RpcRequest>> {
        match ox_jsonrpc::parse_request(line) {
            Ok(req) => Ok(Some(req)),
            Err(err_resp) => {
                _ = self.writer.send_wire(&err_resp).await?;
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
            _ = self
                .writer
                .send_error(id.cloned(), RpcError::invalid_params("missing params"))
                .await?;
            return Ok(None);
        };

        match serde_json::from_value(value) {
            Ok(parsed) => Ok(Some(parsed)),
            Err(err) => {
                _ = self
                    .writer
                    .send_error(
                        id.cloned(),
                        RpcError::invalid_params(format!("invalid params: {err}")),
                    )
                    .await?;
                Ok(None)
            }
        }
    }
}

async fn recv_plugin_lifecycle(
    rx: &mut Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
) -> Option<PluginLifecycleEvent> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn parse_permission_decision(
    response: &RpcResponse,
    is_offered: impl FnOnce(&str) -> bool,
) -> (PermissionDecision, PermissionDecisionScope) {
    if response.error.is_some() {
        return (PermissionDecision::Deny, PermissionDecisionScope::Once);
    }
    let Some(outcome_obj) = response
        .result
        .as_ref()
        .and_then(|result| result.get("outcome"))
        .and_then(Value::as_object)
    else {
        return (PermissionDecision::Deny, PermissionDecisionScope::Once);
    };
    let outcome = outcome_obj.get("outcome").and_then(Value::as_str);
    let Some(option_id) = outcome_obj.get("optionId").and_then(Value::as_str) else {
        return (PermissionDecision::Deny, PermissionDecisionScope::Once);
    };
    if outcome != Some("selected") || !is_offered(option_id) {
        return (PermissionDecision::Deny, PermissionDecisionScope::Once);
    }
    match option_id {
        "allow_once" => (PermissionDecision::Allow, PermissionDecisionScope::Once),
        "allow_always" => (PermissionDecision::Allow, PermissionDecisionScope::Session),
        "reject_always" => (PermissionDecision::Deny, PermissionDecisionScope::Session),
        _ => (PermissionDecision::Deny, PermissionDecisionScope::Once),
    }
}

#[cfg(test)]
mod tests;
