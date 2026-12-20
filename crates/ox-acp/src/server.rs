//! ACP JSON-RPC 2.0 stdio server loop, request router, and session lifecycle management.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::future::join_all;
use jiff::Timestamp;
use ox_core::agent::{CancellationToken, SteeringMode};
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::hooks::PermissionDecision;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::permissions::PermissionDecisionScope;
use ox_core::plugin::PluginLifecycleEvent;
use ox_core::session::{
    ForkPoint, SessionError, SessionLease, SessionListCursor, SessionRecord, SessionStore,
    generate_session_id,
};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, LineReader, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::commands::{AvailableCommand, build_session_commands};
use crate::config::{build_config_options, build_mode_state};
use crate::permissions::{format_tool_title, permission_channel};
use crate::prompt::PromptInput;
use crate::session_worker::{
    ClientSessionCapabilities, InFlightToolCall, PendingPermissionRegistry, QueuedPrompt,
    SessionCommand, SessionHandle, SessionWorkerInit, ToolCallStartInput,
    encode_user_attachment_content, lock_unpoisoned, record_and_write_tool_call_start,
    spawn_session_worker, write_text_chunk, write_tool_call_result,
};
use crate::updates::build_tool_result_updates;
use crate::writer::{OutboundWriter, WriteStatus, run_writer_loop};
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

struct Server<R, F> {
    reader: LineReader<R>,
    writer: OutboundWriter,
    output_closed: CancellationToken,
    attachment_max_bytes: usize,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    factory: F,
    sessions: HashMap<String, SessionHandle>,
    closing_tasks: HashMap<String, Vec<JoinHandle<()>>>,
    permissions: Arc<PendingPermissionRegistry>,
    client_session_caps: ClientSessionCapabilities,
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

    async fn handle_session_new(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        let parsed: SessionNewParams =
            match ox_jsonrpc::parse_optional_params("session/new", params.unwrap_or(Value::Null)) {
                Ok(parsed) => parsed,
                Err(err) => {
                    _ = self.writer.send_error(id, err).await?;
                    return Ok(());
                }
            };

        if let Err(err) = validate_cwd_param(parsed.cwd.as_deref()) {
            _ = self.writer.send_error(id, err).await?;
            return Ok(());
        }

        let session_id = generate_session_id();
        let (permission_handler, permission_rx) = permission_channel();
        let req = AcpSessionRequest {
            session_id: session_id.clone(),
            cwd: parsed.cwd,
            permission_handler,
        };
        let mut session = match (self.factory)(req).await {
            Ok(session) => session,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::internal_error(format!("failed to create agent: {err:#}")),
                    )
                    .await?;
                return Ok(());
            }
        };

        let session_lease = if let Some(store) = self.session_store.clone() {
            let model = session.agent().config().model.clone();
            let workdir = canonical_workdir(session.agent().workdir());
            let created = lock_unpoisoned(&store).create_session(
                &session_id,
                DEFAULT_ACP_SESSION_TITLE,
                &model,
                &workdir,
            );
            if let Err(err) = created {
                _ = self
                    .writer
                    .send_error(
                        id,
                        crate::internal_error(format!("failed to persist session: {err}")),
                    )
                    .await?;
                return Ok(());
            }
            let Some(lease) = self
                .acquire_session_lease(&store, &session_id, id.clone(), true)
                .await?
            else {
                return Ok(());
            };
            session.agent_mut().set_session(store, &session_id);
            lease
        } else {
            session.agent_mut().set_session_id(&session_id);
            None
        };
        let modes = build_mode_state(session.agent());
        let config_options = build_config_options(&session);
        let (command_catalog, available_commands) = build_session_commands(&session).await;
        self.register_session(
            session_id.clone(),
            session,
            Vec::new(),
            permission_rx,
            true,
            command_catalog,
            session_lease,
        );

        if let Some(id) = id {
            _ = self
                .writer
                .send_result(
                    id,
                    json!({
                        "sessionId": session_id,
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
        self.send_available_commands_update(&session_id, &available_commands)
            .await?;
        Ok(())
    }

    async fn handle_session_list(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.session_store.clone() else {
            _ = self
                .writer
                .send_error(id, RpcError::method_not_found("session/list"))
                .await?;
            return Ok(());
        };

        let parsed: SessionListParams = match ox_jsonrpc::parse_optional_params(
            "session/list",
            params.unwrap_or(Value::Null),
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let cursor = if let Some(token) = parsed.cursor.as_deref() {
            let Some(decoded) = SessionListCursor::decode(token) else {
                _ = self
                    .writer
                    .send_error(id, RpcError::invalid_params("invalid session list cursor"))
                    .await?;
                return Ok(());
            };
            Some(decoded)
        } else {
            None
        };

        let cwd_filter = parsed.cwd.map(|dir| dir.display().to_string());

        let listed = lock_unpoisoned(&store).list_sessions_page(
            cwd_filter.as_deref(),
            cursor.as_ref(),
            DEFAULT_SESSION_LIST_PAGE_SIZE,
            ox_core::session::SessionArchiveFilter::Active,
        );
        let page = match listed {
            Ok(page) => page,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        crate::internal_error(format!("failed to list sessions: {err}")),
                    )
                    .await?;
                return Ok(());
            }
        };

        if let Some(id) = id {
            let result = SessionListResult {
                sessions: page
                    .sessions
                    .into_iter()
                    .map(|record| SessionInfo {
                        session_id: record.id,
                        cwd: record.working_dir,
                        title: (!record.title.is_empty()).then_some(record.title),
                        updated_at: Timestamp::from_millisecond(record.updated_at)
                            .ok()
                            .map(|ts| ts.to_string()),
                    })
                    .collect(),
                next_cursor: page.next_cursor.map(|cursor| cursor.encode()),
            };
            let value = serde_json::to_value(result)?;
            _ = self.writer.send_result(id, value).await?;
        }
        Ok(())
    }

    async fn handle_session_load(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        self.open_persisted_session("session/load", id, params, true)
            .await
    }

    async fn handle_session_resume(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        self.open_persisted_session("session/resume", id, params, false)
            .await
    }

    async fn open_persisted_session(
        &mut self,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
        replay_history: bool,
    ) -> Result<()> {
        let Some(store) = self.session_store.clone() else {
            _ = self
                .writer
                .send_error(id, RpcError::method_not_found(method))
                .await?;
            return Ok(());
        };

        let Some(parsed) = self
            .parse_params::<SessionLoadParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if let Err(err) = validate_cwd_param(parsed.cwd.as_deref()) {
            _ = self.writer.send_error(id, err).await?;
            return Ok(());
        }

        if let Err(err) = ensure_persisted_session_exists(&store, &parsed.session_id) {
            _ = self.writer.send_error(id, err).await?;
            return Ok(());
        }

        self.shutdown_and_await_session(&parsed.session_id).await;

        let (record, messages) = match load_persisted_session(&store, &parsed.session_id) {
            Ok(loaded) => loaded,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let cwd = parsed.cwd.or_else(|| {
            let persisted = PathBuf::from(&record.working_dir);
            persisted.is_dir().then_some(persisted)
        });
        let (permission_handler, permission_rx) = permission_channel();
        let mut session = match (self.factory)(AcpSessionRequest {
            session_id: parsed.session_id.clone(),
            cwd,
            permission_handler,
        })
        .await
        {
            Ok(session) => session,
            Err(err) => {
                let err = RpcError::internal_error(format!("failed to create agent: {err:#}"));
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let Some(session_lease) = self
            .acquire_session_lease(&store, &parsed.session_id, id.clone(), false)
            .await?
        else {
            return Ok(());
        };
        session
            .agent_mut()
            .set_session(Arc::clone(&store), &parsed.session_id);
        if replay_history {
            let tools = Arc::clone(session.agent().tools());
            let workdir = session.agent().workdir().to_path_buf();
            if self
                .replay_session_history(&parsed.session_id, &tools, &workdir, &messages)
                .await?
                == WriteStatus::Closed
            {
                return Ok(());
            }
        }

        let modes = build_mode_state(session.agent());
        let config_options = build_config_options(&session);
        let (command_catalog, available_commands) = build_session_commands(&session).await;
        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.register_session(
            parsed.session_id.clone(),
            session,
            messages,
            permission_rx,
            needs_title_update,
            command_catalog,
            session_lease,
        );

        if let Some(id) = id {
            _ = self
                .writer
                .send_result(
                    id,
                    json!({
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
        self.send_available_commands_update(&parsed.session_id, &available_commands)
            .await?;
        Ok(())
    }

    async fn handle_session_fork(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.session_store.clone() else {
            _ = self
                .writer
                .send_error(id, RpcError::method_not_found("session/fork"))
                .await?;
            return Ok(());
        };

        let Some(parsed) = self
            .parse_params::<SessionLoadParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if let Err(err) = validate_cwd_param(parsed.cwd.as_deref()) {
            _ = self.writer.send_error(id, err).await?;
            return Ok(());
        }

        self.await_closing_session(&parsed.session_id).await;

        let (forked, messages) = match fork_persisted_session(&store, &parsed.session_id) {
            Ok(loaded) => loaded,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let cwd_override = parsed.cwd.is_some();
        let cwd = parsed.cwd.or_else(|| {
            let persisted = PathBuf::from(&forked.working_dir);
            persisted.is_dir().then_some(persisted)
        });
        let (permission_handler, permission_rx) = permission_channel();
        let req = AcpSessionRequest {
            session_id: forked.id.clone(),
            cwd,
            permission_handler,
        };
        let mut session = match (self.factory)(req).await {
            Ok(session) => session,
            Err(err) => {
                if let Err(del_err) = lock_unpoisoned(&store).delete_session(&forked.id) {
                    tracing::warn!(
                        session_id = %forked.id,
                        error = %del_err,
                        "failed to roll back forked ACP session after factory error"
                    );
                }
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::internal_error(format!("failed to create agent: {err:#}")),
                    )
                    .await?;
                return Ok(());
            }
        };

        if cwd_override {
            update_forked_working_dir(&store, &forked, session.agent().workdir());
        }

        let Some(session_lease) = self
            .acquire_session_lease(&store, &forked.id, id.clone(), true)
            .await?
        else {
            return Ok(());
        };
        session
            .agent_mut()
            .set_session(Arc::clone(&store), &forked.id);
        let modes = build_mode_state(session.agent());
        let config_options = build_config_options(&session);
        let (command_catalog, available_commands) = build_session_commands(&session).await;
        let needs_title_update = forked.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.register_session(
            forked.id.clone(),
            session,
            messages,
            permission_rx,
            needs_title_update,
            command_catalog,
            session_lease,
        );

        if let Some(id) = id {
            _ = self
                .writer
                .send_result(
                    id,
                    json!({
                        "sessionId": forked.id,
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
        self.send_available_commands_update(&forked.id, &available_commands)
            .await?;
        Ok(())
    }

    async fn handle_session_close(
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

        let Some(handle) = self.sessions.remove(&parsed.session_id) else {
            let session_id = &parsed.session_id;
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{session_id}`")),
                )
                .await?;
            return Ok(());
        };

        if let Err(tokio::sync::mpsc::error::SendError(SessionCommand::Close { id })) =
            handle.cmd_tx.send(SessionCommand::Close { id })
        {
            let session_id = &parsed.session_id;
            tracing::debug!(session_id = %session_id, "session worker exited before close");
            if !self.output_closed.is_cancelled() {
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::invalid_params(format!("unknown session `{session_id}`")),
                    )
                    .await?;
            }
        }
        self.retire_task(parsed.session_id, handle.join);
        Ok(())
    }

    async fn handle_session_set_mode(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSetModeParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::SetMode {
            id: id.clone(),
            mode_id: parsed.mode_id,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_set_config_option(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSetConfigOptionParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::SetConfigOption {
            id: id.clone(),
            config_id: parsed.config_id,
            value: parsed.value,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_prompt(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionPromptParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if !self.sessions.contains_key(&parsed.session_id) {
            let session_id = &parsed.session_id;
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{session_id}`")),
                )
                .await?;
            return Ok(());
        }

        let content = match parsed.prompt.into_content_blocks(self.attachment_max_bytes) {
            Ok(content) => content,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(id, RpcError::invalid_params(err))
                    .await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Prompt(QueuedPrompt {
            id: id.clone(),
            user_message: Message {
                role: Role::User,
                content,
            },
        });
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_steering(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSteeringParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let mode = match parsed.mode.as_deref() {
            None | Some("queue") => SteeringMode::Queue,
            Some("interrupt") => SteeringMode::Interrupt,
            Some(other) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::invalid_params(format!(
                            "invalid steering mode `{other}`: expected `queue` or `interrupt`"
                        )),
                    )
                    .await?;
                return Ok(());
            }
        };

        let message = match parsed
            .prompt
            .into_steering_message(self.attachment_max_bytes)
        {
            Ok(message) => message,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(id, RpcError::invalid_params(err))
                    .await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Steer {
            id: id.clone(),
            message,
            mode,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_request)
            .await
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
        let cmd = SessionCommand::CancelSession { id: id.clone() };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn dispatch_session_command(
        &mut self,
        session_id: &str,
        id: Option<Value>,
        cmd: SessionCommand,
        unknown_err: fn(String) -> RpcError,
    ) -> Result<()> {
        if let Some(handle) = self.sessions.get(session_id)
            && handle.cmd_tx.send(cmd).is_ok()
        {
            return Ok(());
        }
        _ = self
            .writer
            .send_error(id, unknown_err(format!("unknown session `{session_id}`")))
            .await?;
        Ok(())
    }

    async fn handle_cancel_request(
        &mut self,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        if let Some(id) = id {
            _ = self.writer.send_result(id, json!({})).await?;
        }
        let target_field = if method == CANCEL_REQUEST_UNDERSCORE_METHOD {
            "requestId"
        } else {
            "id"
        };
        let Some(target_id) = params.as_ref().and_then(|v| v.get(target_field)).cloned() else {
            return Ok(());
        };
        for handle in self.sessions.values() {
            _ = handle.cmd_tx.send(SessionCommand::CancelRequest {
                target_id: target_id.clone(),
            });
        }
        Ok(())
    }

    async fn send_available_commands_update(
        &mut self,
        session_id: &str,
        available_commands: &[AvailableCommand],
    ) -> Result<()> {
        _ = self
            .writer
            .send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": available_commands,
                }),
            )
            .await?;
        Ok(())
    }

    async fn acquire_session_lease(
        &mut self,
        store: &Mutex<SessionStore>,
        session_id: &str,
        id: Option<Value>,
        delete_on_err: bool,
    ) -> Result<Option<Option<SessionLease>>> {
        let acquired = lock_unpoisoned(store).acquire_lease(session_id);
        match acquired {
            Ok(lease) => Ok(Some(lease)),
            Err(err) => {
                if delete_on_err {
                    _ = lock_unpoisoned(store).delete_session(session_id);
                }
                _ = self
                    .writer
                    .send_error(
                        id,
                        crate::internal_error(format!("failed to acquire session lease: {err}")),
                    )
                    .await?;
                Ok(None)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "register_session forwards the session worker initialization fields"
    )]
    fn register_session(
        &mut self,
        session_id: String,
        session: AcpSession,
        messages: Vec<Message>,
        permission_rx: tokio::sync::mpsc::UnboundedReceiver<
            crate::permissions::PendingAcpPermission,
        >,
        needs_title_update: bool,
        command_catalog: HeadlessCommandCatalog,
        session_lease: Option<SessionLease>,
    ) {
        if let Some(old) = self.sessions.remove(&session_id) {
            _ = old.cmd_tx.send(SessionCommand::Shutdown);
            self.retire_task(session_id.clone(), old.join);
        }
        let handle = spawn_session_worker(SessionWorkerInit {
            session_id: session_id.clone(),
            session,
            messages,
            permission_rx,
            needs_title_update,
            command_catalog,
            writer: self.writer.clone(),
            permissions: Arc::clone(&self.permissions),
            session_store: self.session_store.clone(),
            session_lease,
            client_session_caps: self.client_session_caps,
        });
        self.sessions.insert(session_id, handle);
    }

    fn retire_task(&mut self, session_id: String, join: JoinHandle<()>) {
        self.closing_tasks.retain(|_, handles| {
            handles.retain(|handle| !handle.is_finished());
            !handles.is_empty()
        });
        self.closing_tasks.entry(session_id).or_default().push(join);
    }

    async fn shutdown_and_await_session(&mut self, session_id: &str) {
        if let Some(old) = self.sessions.remove(session_id) {
            _ = old.cmd_tx.send(SessionCommand::Shutdown);
            _ = old.join.await;
        }
        self.await_closing_session(session_id).await;
    }

    async fn await_closing_session(&mut self, session_id: &str) {
        if let Some(handles) = self.closing_tasks.remove(session_id) {
            _ = join_all(handles).await;
        }
    }

    async fn replay_session_history(
        &mut self,
        session_id: &str,
        tools: &ToolRegistry,
        workdir: &Path,
        messages: &[Message],
    ) -> Result<WriteStatus> {
        let mut tool_calls: HashMap<String, InFlightToolCall> = HashMap::new();
        for message in messages {
            for block in &message.content {
                let status = match (message.role, block) {
                    (Role::User, ContentBlock::Text { text }) => {
                        write_text_chunk(&self.writer, session_id, "user_message_chunk", text).await
                    }

                    (
                        Role::User,
                        ContentBlock::Attachment {
                            media_type,
                            filename,
                            source,
                        },
                    ) => {
                        self.replay_user_attachment(
                            session_id,
                            media_type,
                            filename.as_deref(),
                            source,
                        )
                        .await?
                    }

                    (
                        Role::User,
                        ContentBlock::ToolResult {
                            call_id,
                            content,
                            is_error,
                        },
                    ) => {
                        let in_flight = tool_calls.remove(call_id);
                        let title = in_flight
                            .as_ref()
                            .map_or_else(|| format_tool_title("tool", None), |t| t.title.clone());
                        let update = build_tool_result_updates(
                            in_flight.as_ref().map(|t| &t.arguments),
                            content,
                            *is_error,
                            None,
                            workdir,
                        );
                        write_tool_call_result(
                            &self.writer,
                            session_id,
                            call_id,
                            &title,
                            content,
                            *is_error,
                            update,
                        )
                        .await
                    }

                    (Role::Assistant, ContentBlock::Text { text }) => {
                        write_text_chunk(&self.writer, session_id, "agent_message_chunk", text)
                            .await
                    }

                    (Role::Assistant, ContentBlock::Reasoning { text, .. }) => {
                        write_text_chunk(&self.writer, session_id, "agent_thought_chunk", text)
                            .await
                    }

                    (
                        Role::Assistant,
                        ContentBlock::ToolCall {
                            id: call_id,
                            name,
                            arguments,
                            ..
                        },
                    ) => {
                        let summary = tools.display_summary(name, arguments);
                        record_and_write_tool_call_start(
                            &self.writer,
                            session_id,
                            tools,
                            workdir,
                            &mut tool_calls,
                            ToolCallStartInput {
                                call_id,
                                name,
                                summary: summary.as_deref(),
                                arguments: arguments.clone(),
                            },
                        )
                        .await
                    }

                    _ => WriteStatus::Written,
                };
                if status == WriteStatus::Closed {
                    return Ok(WriteStatus::Closed);
                }
            }
        }
        Ok(WriteStatus::Written)
    }

    async fn replay_user_attachment(
        &mut self,
        session_id: &str,
        media_type: &str,
        filename: Option<&str>,
        source: &ox_core::message::AttachmentSource,
    ) -> Result<WriteStatus> {
        let Some(content) = encode_user_attachment_content(media_type, filename, source) else {
            return Ok(WriteStatus::Written);
        };
        self.writer
            .send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": content,
                }),
            )
            .await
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

fn validate_cwd_param(cwd: Option<&Path>) -> std::result::Result<(), RpcError> {
    if let Some(dir) = cwd
        && !dir.is_dir()
    {
        return Err(RpcError::invalid_params(format!(
            "working directory does not exist or is not a directory: {}",
            dir.display()
        )));
    }
    Ok(())
}

fn canonical_workdir(path: &Path) -> String {
    SessionStore::normalize_working_dir(&path.display().to_string())
}

fn ensure_persisted_session_exists(
    store: &Mutex<SessionStore>,
    session_id: &str,
) -> std::result::Result<(), RpcError> {
    match lock_unpoisoned(store).get_session(session_id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(RpcError::invalid_params(format!(
            "unknown session `{session_id}`"
        ))),
        Err(err) => Err(crate::internal_error(format!(
            "failed to load session `{session_id}`: {err}"
        ))),
    }
}

fn load_persisted_session(
    store: &Mutex<SessionStore>,
    session_id: &str,
) -> std::result::Result<(SessionRecord, Vec<Message>), RpcError> {
    let guard = lock_unpoisoned(store);
    match guard.get_session(session_id) {
        Ok(Some(record)) => guard
            .load_hydrated_active_messages(session_id)
            .map(|messages| (record, messages))
            .map_err(|err| {
                crate::internal_error(format!(
                    "failed to load messages for session `{session_id}`: {err}"
                ))
            }),
        Ok(None) => Err(RpcError::invalid_params(format!(
            "unknown session `{session_id}`"
        ))),
        Err(err) => Err(crate::internal_error(format!(
            "failed to load session `{session_id}`: {err}"
        ))),
    }
}

fn fork_persisted_session(
    store: &Mutex<SessionStore>,
    source_id: &str,
) -> std::result::Result<(SessionRecord, Vec<Message>), RpcError> {
    let guard = lock_unpoisoned(store);
    let forked = match guard.fork_session(source_id, ForkPoint::Head) {
        Ok(record) => record,
        Err(SessionError::NotFound { .. }) => {
            return Err(RpcError::invalid_params(format!(
                "unknown session `{source_id}`"
            )));
        }
        Err(err) => {
            return Err(crate::internal_error(format!(
                "failed to fork session `{source_id}`: {err}"
            )));
        }
    };
    let messages = match guard.load_hydrated_active_messages(&forked.id) {
        Ok(messages) => messages,
        Err(err) => {
            _ = guard.delete_session(&forked.id);
            let forked_id = &forked.id;
            return Err(crate::internal_error(format!(
                "failed to load messages for forked session `{forked_id}`: {err}"
            )));
        }
    };
    Ok((forked, messages))
}

fn update_forked_working_dir(store: &Mutex<SessionStore>, forked: &SessionRecord, dir: &Path) {
    let workdir = canonical_workdir(dir);
    if workdir != forked.working_dir
        && let Err(err) = lock_unpoisoned(store).update_working_dir(&forked.id, &workdir)
    {
        tracing::warn!(
            session_id = %forked.id,
            error = %err,
            "failed to update working_dir for forked ACP session"
        );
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

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    client_capabilities: Option<RawClientCapabilities>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClientCapabilities {
    session: Option<RawClientSessionCapabilities>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClientSessionCapabilities {
    compaction: Option<bool>,
    notices: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionNewParams {
    cwd: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionListParams {
    cwd: Option<PathBuf>,
    cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionInfo {
    session_id: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionListResult {
    sessions: Vec<SessionInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionLoadParams {
    session_id: String,
    cwd: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionSetModeParams {
    session_id: String,
    mode_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionSetConfigOptionParams {
    session_id: String,
    config_id: String,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPromptParams {
    session_id: String,
    prompt: PromptInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionSteeringParams {
    session_id: String,
    prompt: PromptInput,
    mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCancelParams {
    session_id: String,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use anyhow::anyhow;
    use ox_core::agent::{PermissionHandler as _, PermissionRequest};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use ox_core::permissions::PermissionDecisionScope;
    use ox_core::session::SessionStore;
    use ox_core::test_support::{AgentTestBuilder, TEST_MODEL};
    use ox_jsonrpc::{LineReader, Response as RpcResponse, RpcError};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::{DispatchOutcome, Server, parse_permission_decision};
    use crate::permissions::permission_channel;
    use crate::session_worker::{
        ClientSessionCapabilities, PendingPermissionRegistry, permission_options_for,
    };
    use crate::writer::OutboundWriter;
    use crate::{AcpSession, AcpSessionRequest};

    type DummyFactory = fn(AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>>;

    fn dummy_factory(_req: AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>> {
        std::future::ready(Err(anyhow!("unused in unit test")))
    }

    fn test_server() -> (
        Server<tokio::io::Empty, DummyFactory>,
        mpsc::Receiver<String>,
    ) {
        let (outbound, out_rx, output_closed) = OutboundWriter::channel();
        let server = Server {
            reader: LineReader::new(tokio::io::empty()),
            writer: outbound,
            output_closed,
            attachment_max_bytes: 1024,
            session_store: None,
            plugin_lifecycle_rx: None,
            factory: dummy_factory as DummyFactory,
            sessions: HashMap::new(),
            closing_tasks: HashMap::new(),
            permissions: Arc::new(PendingPermissionRegistry::new()),
            client_session_caps: ClientSessionCapabilities::default(),
        };
        (server, out_rx)
    }

    fn drain_outbound(rx: &mut mpsc::Receiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(line) = rx.try_recv() {
            out.push(serde_json::from_str(&line).expect("valid json-rpc line"));
        }
        out
    }

    #[tokio::test]
    async fn handle_line_returns_jsonrpc_errors_for_malformed_frames() {
        let cases = [
            ("{not valid json", Value::Null, -32700),
            (
                r#"{"jsonrpc":"2.0","id":42,"method":123}"#,
                json!(42),
                -32600,
            ),
            (r#"{"jsonrpc":"2.0","id":42}"#, json!(42), -32600),
        ];

        for (line, expected_id, expected_code) in cases {
            let (mut server, mut out_rx) = test_server();

            let outcome = server
                .handle_line(line)
                .await
                .expect("handle_line should succeed");

            assert!(
                matches!(outcome, DispatchOutcome::Continue),
                "line {line:?}"
            );
            let lines = drain_outbound(&mut out_rx);
            assert_eq!(lines.len(), 1, "line {line:?}");
            assert_eq!(lines[0]["id"], expected_id, "line {line:?}");
            assert_eq!(
                lines[0]["error"]["code"],
                json!(expected_code),
                "line {line:?}"
            );
        }
    }

    #[tokio::test]
    async fn session_new_rejects_nonexistent_cwd_with_invalid_params() {
        let (mut server, mut out_rx) = test_server();
        let line = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "session/new",
            "params": { "cwd": "/nonexistent/ox-acp-cwd" },
        })
        .to_string();

        let outcome = server
            .handle_line(&line)
            .await
            .expect("handle_line should succeed");

        assert!(matches!(outcome, DispatchOutcome::Continue));
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(7));
        assert_eq!(lines[0]["error"]["code"], json!(-32602));
        let msg = lines[0]["error"]["message"]
            .as_str()
            .expect("error message");
        assert!(msg.contains("working directory does not exist"), "{msg}");
    }

    #[tokio::test]
    async fn session_new_preserves_factory_error_cause_chain() {
        let (outbound, mut out_rx, output_closed) = OutboundWriter::channel();
        let mut server = Server {
            reader: LineReader::new(tokio::io::empty()),
            writer: outbound,
            output_closed,
            attachment_max_bytes: 1024,
            session_store: None,
            plugin_lifecycle_rx: None,
            factory: |_req: AcpSessionRequest| {
                std::future::ready(Err(anyhow!("root cause").context("outer context")))
            },
            sessions: HashMap::new(),
            closing_tasks: HashMap::new(),
            permissions: Arc::new(PendingPermissionRegistry::new()),
            client_session_caps: ClientSessionCapabilities::default(),
        };
        let line = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "session/new",
            "params": {},
        })
        .to_string();

        _ = server
            .handle_line(&line)
            .await
            .expect("handle_line should succeed");

        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["error"]["code"], json!(-32603));
        let msg = lines[0]["error"]["message"]
            .as_str()
            .expect("error message");
        assert!(
            msg.contains("outer context") && msg.contains("root cause"),
            "expected full cause chain, got: {msg}"
        );
    }

    #[test]
    fn parse_permission_decision_fails_closed_on_error_malformed_and_cancelled() {
        let cases = [
            (
                "json-rpc error",
                RpcResponse::err(json!("perm-1"), RpcError::internal_error("client failed")),
            ),
            (
                "missing outcome object",
                RpcResponse::ok(json!("perm-2"), json!({})),
            ),
            (
                "non-object outcome",
                RpcResponse::ok(json!("perm-3"), json!({ "outcome": "selected" })),
            ),
            (
                "cancelled outcome",
                RpcResponse::ok(
                    json!("perm-4"),
                    json!({ "outcome": { "outcome": "cancelled" } }),
                ),
            ),
        ];

        for (label, response) in cases {
            assert_eq!(
                parse_permission_decision(&response, |_| true),
                (PermissionDecision::Deny, PermissionDecisionScope::Once),
                "case `{label}`"
            );
        }
    }

    #[tokio::test]
    async fn handle_permission_response_rejects_unoffered_option_ids() {
        let (server, _out_rx) = test_server();
        let (handler, mut perm_rx) = permission_channel();

        let unoffered_task = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move {
                handler
                    .check(&PermissionRequest::new("exit_plan_mode", &json!({})))
                    .await
            }
        });
        let pending = perm_rx.recv().await.expect("pending exit_plan_mode");
        let offered =
            permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
        let req_id = server.permissions.register(pending, offered);

        let reply = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } },
        })
        .to_string();
        server.handle_permission_response(&reply);

        assert_eq!(
            unoffered_task.await.expect("join unoffered task"),
            PermissionDecision::Deny,
            "unoffered allow_always must fail closed"
        );

        let allowed_once_task = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move {
                handler
                    .check(&PermissionRequest::new("exit_plan_mode", &json!({})))
                    .await
            }
        });
        let pending = perm_rx.recv().await.expect("pending exit_plan_mode once");
        let offered =
            permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
        let req_id = server.permissions.register(pending, offered);

        let reply = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } },
        })
        .to_string();
        server.handle_permission_response(&reply);

        assert_eq!(
            allowed_once_task.await.expect("join allow_once task"),
            PermissionDecision::Allow,
            "offered allow_once must succeed"
        );

        let cacheable_task = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move {
                handler
                    .check(&PermissionRequest::new(
                        "bash",
                        &json!({ "command": "echo hi" }),
                    ))
                    .await
            }
        });
        let pending = perm_rx.recv().await.expect("pending bash");
        assert!(pending.cache_target.is_cacheable());
        let offered =
            permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
        let req_id = server.permissions.register(pending, offered);

        let reply = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } },
        })
        .to_string();
        server.handle_permission_response(&reply);

        assert_eq!(
            cacheable_task.await.expect("join cacheable task"),
            PermissionDecision::Allow,
            "offered allow_always on cacheable request must succeed"
        );
    }

    struct ActiveCallbackGuard {
        active: Arc<AtomicBool>,
    }

    impl Drop for ActiveCallbackGuard {
        fn drop(&mut self) {
            self.active.store(false, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn pipelined_close_and_resume_awaits_previous_worker_teardown() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session(
                "s-race",
                "Race session",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("create persisted session");

        let active = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));
        let creations = Arc::new(AtomicUsize::new(0));
        let workdir = dir.path().to_path_buf();

        let (outbound, mut out_rx, output_closed) = OutboundWriter::channel();
        let mut server = Server {
            reader: LineReader::new(tokio::io::empty()),
            writer: outbound,
            output_closed,
            attachment_max_bytes: 1024,
            session_store: Some(Arc::clone(&store)),
            plugin_lifecycle_rx: None,
            factory: {
                let active = Arc::clone(&active);
                let overlapped = Arc::clone(&overlapped);
                let creations = Arc::clone(&creations);
                move |_req: AcpSessionRequest| {
                    if active.swap(true, Ordering::SeqCst) {
                        overlapped.store(true, Ordering::SeqCst);
                    }
                    let mut agent = AgentTestBuilder::new(&workdir).build();
                    if creations.fetch_add(1, Ordering::SeqCst) == 0 {
                        agent = agent.with_hooks(HookRunner::new(vec![HookConfig {
                            event: HookEvent::SessionEnd,
                            matchers: Vec::new(),
                            command: vec!["sleep".into(), "0.1".into()],
                            timeout_ms: Some(5_000),
                            on_error: HookErrorPolicy::default(),
                        }]));
                    }
                    let guard = ActiveCallbackGuard {
                        active: Arc::clone(&active),
                    };
                    let session = AcpSession::new(agent).with_on_model_change(move |_| {
                        let _keep = &guard;
                    });
                    std::future::ready(Ok(session))
                }
            },
            sessions: HashMap::new(),
            closing_tasks: HashMap::new(),
            permissions: Arc::new(PendingPermissionRegistry::new()),
            client_session_caps: ClientSessionCapabilities::default(),
        };

        let request = |id: u64, method: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": { "sessionId": "s-race" },
            })
            .to_string()
        };

        _ = server
            .handle_line(&request(1, "session/resume"))
            .await
            .expect("resume 1");
        assert!(active.load(Ordering::SeqCst));

        _ = server
            .handle_line(&request(2, "session/close"))
            .await
            .expect("close 1");
        _ = server
            .handle_line(&request(3, "session/resume"))
            .await
            .expect("resume 2");

        assert!(
            !overlapped.load(Ordering::SeqCst),
            "reopened session must wait for previous worker teardown before factory runs"
        );
        assert!(
            active.load(Ordering::SeqCst),
            "reopened session registration must remain active after previous worker closes"
        );

        let lines = drain_outbound(&mut out_rx);
        assert!(lines.iter().any(|msg| msg["id"] == json!(2)));
        assert!(lines.iter().any(|msg| msg["id"] == json!(3)));

        server.shutdown_all(None).await.expect("shutdown server");
    }
}
