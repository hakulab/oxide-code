//! Per-client JSON-RPC 2.0 connection loop and ACP request dispatch for [`SessionHost`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use jiff::Timestamp;
use ox_core::agent::{CancellationToken, SteeringMode};
use ox_core::message::Message;
use ox_core::session::{
    ForkPoint, SessionArchiveFilter, SessionError, SessionLease, SessionListCursor, SessionRecord,
    SessionStore, generate_session_id, with_session_store,
};
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, LineReader, ParsedFrame, Response as RpcResponse, RpcError,
};
use ox_protocol::session::{
    SESSION_BTW_METHOD, SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD,
    SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD,
    SESSION_STEERING_METHOD, SessionBtwParams, SessionCloseParams, SessionCloseResult,
    SessionCompactParams, SessionContextMetadataParams, SessionDetachTaskParams, SessionForkParams,
    SessionInjectContextParams, SessionInvokePluginCommandParams, SessionRewindParams,
};
use ox_sys::sync::lock_unpoisoned;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::AsyncRead;
use tokio::sync::mpsc;

use super::lifecycle::{
    BuiltSessionRequest, InitialClientAttach, SessionActivationGuard, SessionRegistration,
    SessionUiSnapshot, attach_terminal_shutdown, serialize_session_ui_state,
};
use super::{
    AttachClientArgs, ConnectionContext, DEFAULT_ACP_SESSION_TITLE, ExtraMethodHandler,
    ExtraMethodOutcome, HostState, HostedSession, SessionDetachHandles, SessionHost,
    canonical_workdir,
};
use crate::client_router::{
    AttachMode, AttachedClientRouter, ELICITATION_RPC_ID_PREFIX, PERMISSION_RPC_ID_PREFIX,
};
use crate::client_rpc::{CLIENT_RPC_ID_PREFIX, PendingClientRpcRegistry};
use crate::commands::build_session_commands;
use crate::event_bus::{ClientId, ReplayMode};
use crate::server::protocol::{
    AcpClientCapabilities, InitializeParams, SessionCancelParams, SessionInfo, SessionListParams,
    SessionListResult, SessionLoadParams, SessionNewParams, SessionPromptParams,
    SessionSetConfigOptionParams, SessionSetModeParams, SessionSteeringParams, parse_mcp_servers,
};
use crate::server::replay::replay_session_history;
use crate::session_worker::{
    InvokePluginCommandRequest, QueuedPrompt, SessionCommand, SteeringAction,
};
use crate::writer::{OutboundWriter, WriteStatus, parse_optional_params, parse_required_params};
use crate::{ACP_CANCEL_REQUEST_METHOD, AcpMcpServer, AcpSession};

const ACP_PROTOCOL_VERSION: u32 = 1;
const DEFAULT_SESSION_LIST_PAGE_SIZE: usize = 50;

enum DispatchOutcome {
    Continue,
    CloseConnection(Option<Value>),
}

enum SessionCloseAction {
    Detach {
        handles: SessionDetachHandles,
        remaining_clients: usize,
    },
    Close(HostedSession),
    NotFound,
}

struct PersistedSessionOpen {
    session_id: String,
    cwd: Option<PathBuf>,
    mcp_servers: Vec<AcpMcpServer>,
    id: Option<Value>,
    replay_history: bool,
    untrusted: bool,
}

struct LiveSessionOpenCheck {
    live_untrusted: bool,
    cwd_mismatch: Option<(String, String)>,
}

pub(super) struct ClientConnection<R> {
    client_id: ClientId,
    host: Arc<SessionHost>,
    reader: LineReader<R>,
    writer: OutboundWriter,
    output_closed: CancellationToken,
    client_rpc: Arc<PendingClientRpcRegistry>,
    client_caps: AcpClientCapabilities,
    extra_handler: Option<Arc<dyn ExtraMethodHandler>>,
}

impl<R> Drop for ClientConnection<R> {
    fn drop(&mut self) {
        self.client_rpc.cancel_all();
        self.host.detach_client_all(self.client_id);
    }
}

impl<R: AsyncRead + Unpin> ClientConnection<R> {
    pub(super) fn new(
        client_id: ClientId,
        host: Arc<SessionHost>,
        reader: R,
        writer: OutboundWriter,
        output_closed: CancellationToken,
        extra_handler: Option<Arc<dyn ExtraMethodHandler>>,
    ) -> Self {
        Self {
            client_id,
            host,
            reader: LineReader::new(reader),
            writer,
            output_closed,
            client_rpc: Arc::new(PendingClientRpcRegistry::new()),
            client_caps: AcpClientCapabilities::default(),
            extra_handler,
        }
    }

    pub(super) async fn run(mut self) -> Result<()> {
        let mut shutdown_id = None;
        let loop_res = self.run_loop(&mut shutdown_id).await;

        self.client_rpc.cancel_all();
        if self.host.config.single_connection_mode {
            self.host.shutdown_all().await;
        }
        self.host.detach_client_all(self.client_id);

        let reply_res = if let Some(id) = shutdown_id {
            _ = self.writer.send_result(id, json!({})).await?;
            Ok(())
        } else {
            Ok(())
        };

        drop(self);
        loop_res?;
        reply_res
    }

    async fn run_loop(&mut self, shutdown_id: &mut Option<Value>) -> Result<()> {
        loop {
            let line = tokio::select! {
                biased;
                () = self.output_closed.cancelled() => break,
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
                DispatchOutcome::CloseConnection(id) => {
                    *shutdown_id = id;
                    break;
                }
            }
        }
        Ok(())
    }

    async fn handle_line(&mut self, line: &str) -> Result<DispatchOutcome> {
        let req = match ox_jsonrpc::parse_frame(line) {
            Ok(ParsedFrame::Response(resp)) => {
                self.handle_client_response(resp).await;
                return Ok(DispatchOutcome::Continue);
            }
            Ok(ParsedFrame::Request(req)) => req,
            Err(err_resp) => {
                _ = self.writer.send_wire(&err_resp).await?;
                return Ok(DispatchOutcome::Continue);
            }
        };

        match req.method.as_str() {
            "initialize" => self.handle_initialize(req.id, req.params).await?,
            "session/new" => self.handle_session_new(req.id, req.params).await?,
            "session/list" => self.handle_session_list(req.id, req.params).await?,
            "session/load" => self.handle_session_load(req.id, req.params).await?,
            "session/resume" => self.handle_session_resume(req.id, req.params).await?,
            SESSION_FORK_METHOD => self.handle_session_fork(req.id, req.params).await?,
            SESSION_CLOSE_METHOD => self.handle_session_close(req.id, req.params).await?,
            "session/set_mode" => self.handle_session_set_mode(req.id, req.params).await?,
            "session/set_config_option" => {
                self.handle_session_set_config_option(req.id, req.params)
                    .await?;
            }
            "session/prompt" => self.handle_session_prompt(req.id, req.params).await?,
            SESSION_STEERING_METHOD => self.handle_session_steering(req.id, req.params).await?,
            SESSION_REWIND_METHOD => self.handle_session_rewind(req.id, req.params).await?,
            SESSION_COMPACT_METHOD => self.handle_session_compact(req.id, req.params).await?,
            SESSION_BTW_METHOD => self.handle_session_btw(req.id, req.params).await?,
            SESSION_DETACH_TASK_METHOD => {
                self.handle_session_detach_task(req.id, req.params).await?;
            }
            SESSION_CONTEXT_METADATA_METHOD => {
                self.handle_session_context_metadata(req.id, req.params)
                    .await?;
            }
            SESSION_INJECT_CONTEXT_METHOD => {
                self.handle_session_inject_context(req.id, req.params)
                    .await?;
            }
            SESSION_INVOKE_PLUGIN_COMMAND_METHOD => {
                self.handle_session_invoke_plugin_command(req.id, req.params)
                    .await?;
            }
            "session/cancel" => self.handle_session_cancel(req.id, req.params).await?,
            ACP_CANCEL_REQUEST_METHOD | CANCEL_REQUEST_METHOD => {
                self.handle_cancel_request(&req.method, req.id, req.params)
                    .await?;
            }
            "shutdown" => return Ok(DispatchOutcome::CloseConnection(req.id)),
            other => {
                if let Some(handler) = &self.extra_handler {
                    let ctx = ConnectionContext {
                        client_id: self.client_id,
                        writer: &self.writer,
                        client_caps: self.client_caps,
                        client_rpc: &self.client_rpc,
                        host: &self.host,
                    };
                    match handler
                        .handle_method(&ctx, other, req.id.clone(), req.params)
                        .await?
                    {
                        ExtraMethodOutcome::Handled => return Ok(DispatchOutcome::Continue),
                        ExtraMethodOutcome::CloseConnection(id) => {
                            return Ok(DispatchOutcome::CloseConnection(id));
                        }
                        ExtraMethodOutcome::NotFound => {}
                    }
                }
                _ = self
                    .writer
                    .send_error(req.id, RpcError::method_not_found(other))
                    .await?;
            }
        }
        Ok(DispatchOutcome::Continue)
    }

    async fn handle_client_response(&self, resp: RpcResponse) {
        if resp
            .id
            .as_str()
            .is_some_and(|id_str| id_str.starts_with(CLIENT_RPC_ID_PREFIX))
        {
            let id = resp.id.clone();
            if !self.client_rpc.resolve(resp) {
                tracing::debug!(id = %id, "ignoring unmatched client RPC response");
            }
            return;
        }
        if resp
            .id
            .as_str()
            .is_some_and(|id_str| id_str.starts_with(PERMISSION_RPC_ID_PREFIX))
        {
            let routers = self.attached_client_routers();
            for router in routers {
                if router
                    .resolve_permission_response(self.client_id, &resp)
                    .await
                {
                    return;
                }
            }
            tracing::debug!(id = %resp.id, "ignoring unmatched permission response");
            return;
        }
        if resp
            .id
            .as_str()
            .is_some_and(|id_str| id_str.starts_with(ELICITATION_RPC_ID_PREFIX))
        {
            let routers = self.attached_client_routers();
            for router in routers {
                if router
                    .resolve_elicitation_response(self.client_id, &resp)
                    .await
                {
                    return;
                }
            }
            tracing::debug!(id = %resp.id, "ignoring unmatched elicitation response");
            return;
        }
        tracing::debug!(id = %resp.id, "ignoring unmatched JSON-RPC response");
    }

    fn attached_client_routers(&self) -> Vec<Arc<AttachedClientRouter>> {
        let guard = lock_unpoisoned(&self.host.state);
        let Some(attached) = guard.client_attachments.get(&self.client_id) else {
            return Vec::new();
        };
        attached
            .keys()
            .filter_map(|sid| {
                guard
                    .sessions
                    .get(sid)
                    .map(|s| Arc::clone(&s.client_router))
            })
            .collect()
    }

    async fn handle_initialize(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        if let Some(raw_params) = params
            && !raw_params.is_null()
            && let Ok(parsed) = serde_json::from_value::<InitializeParams>(raw_params)
            && let Some(caps) = parsed.client_capabilities
        {
            self.client_caps = AcpClientCapabilities::from_raw(&caps);
        }

        if let Some(id) = id {
            let has_store = self.host.config.session_store.is_some();
            let session_capabilities = if has_store {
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
                    "loadSession": has_store,
                    "sessionCapabilities": session_capabilities,
                    "mcpCapabilities": {
                        "http": true,
                        "sse": false,
                    },
                    "promptCapabilities": {
                        "embeddedContext": true,
                        "image": true,
                        "audio": true,
                    },
                    "_meta": {
                        "steering": true,
                        "rewind": true,
                        "compact": true,
                        "btw": true,
                        "detachTask": true,
                        "contextMetadata": true,
                        "injectContext": true,
                        "invokePluginCommand": true,
                    },
                },
                "authMethods": [],
            });
            _ = self.writer.send_result(id, result).await?;
        }
        Ok(())
    }

    async fn handle_session_new(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        let Some(parsed) = parse_optional_params::<SessionNewParams>(
            &self.writer,
            "session/new",
            id.as_ref(),
            params,
        )
        .await?
        else {
            return Ok(());
        };

        let mcp_servers = match validate_cwd_param(parsed.cwd.as_deref())
            .and_then(|()| parse_mcp_servers(parsed.mcp_servers))
        {
            Ok(servers) => servers,
            Err(err) => return self.writer.send_error(id, err).await.map(|_| ()),
        };

        let session_id = generate_session_id();
        let built = self
            .build_session_request(
                session_id.clone(),
                parsed.cwd,
                mcp_servers,
                false,
                parsed.untrusted,
            )
            .await;
        let mut session = match self.host.factory.create_session(built.req).await {
            Ok(session) => session,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        crate::internal_error(format!("failed to create agent: {err:#}")),
                    )
                    .await?;
                return Ok(());
            }
        };
        attach_terminal_shutdown(&mut session, Arc::clone(&built.capability_router));

        let session_lease = if let Some(store) = self.host.config.session_store.clone() {
            let model = session.agent().config().model.clone();
            let workdir = canonical_workdir(session.agent().workdir());
            let sid = session_id.clone();
            let created = with_session_store(&store, move |guard| {
                guard.create_session(&sid, DEFAULT_ACP_SESSION_TITLE, &model, &workdir)
            })
            .await;
            if let Err(err) = created {
                session.run_shutdown().await;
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
                .acquire_session_lease(&mut session, &store, &session_id, id.clone(), true)
                .await?
            else {
                return Ok(());
            };
            session
                .agent_mut()
                .set_session_async(store, &session_id)
                .await;
            lease
        } else {
            session.agent_mut().set_session_id(&session_id);
            None
        };

        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id,
                session,
                messages: Vec::new(),
                permission_rx: built.permission_rx,
                client_router: built.client_router,
                capability_router: built.capability_router,
                needs_title_update: true,
                title: None,
                session_lease,
                initial_cost_micros: None,
                created_at_ms: Timestamp::now().as_millisecond(),
                auto_close_when_idle_detached: false,
            },
            true,
        )
        .await
    }

    async fn handle_session_list(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.host.config.session_store.clone() else {
            _ = self
                .writer
                .send_error(id, RpcError::method_not_found("session/list"))
                .await?;
            return Ok(());
        };

        let Some(parsed) = parse_optional_params::<SessionListParams>(
            &self.writer,
            "session/list",
            id.as_ref(),
            params,
        )
        .await?
        else {
            return Ok(());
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
        let listed = with_session_store(&store, move |guard| {
            guard.list_sessions_page(
                cwd_filter.as_deref(),
                cursor.as_ref(),
                DEFAULT_SESSION_LIST_PAGE_SIZE,
                SessionArchiveFilter::Active,
            )
        })
        .await;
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

    async fn handle_session_fork(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.host.config.session_store.clone() else {
            _ = self
                .writer
                .send_error(id, RpcError::method_not_found("session/fork"))
                .await?;
            return Ok(());
        };

        let Some(parsed) = self
            .parse_params::<SessionForkParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let mcp_servers = match validate_cwd_param(parsed.cwd.as_deref())
            .and_then(|()| parse_mcp_servers(parsed.mcp_servers))
        {
            Ok(servers) => servers,
            Err(err) => return self.writer.send_error(id, err).await.map(|_| ()),
        };

        self.host.await_closing_session(&parsed.session_id).await;

        let fork_point = parsed.fork_point.map_or(ForkPoint::Head, Into::into);
        let (forked, messages) =
            match fork_persisted_session(&store, &parsed.session_id, fork_point).await {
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
        let built = self
            .build_session_request(
                forked.id.clone(),
                cwd,
                mcp_servers,
                parsed.read_only,
                parsed.untrusted,
            )
            .await;
        let mut session = match self.host.factory.create_session(built.req).await {
            Ok(session) => session,
            Err(err) => {
                rollback_forked_session(&store, &forked.id).await;
                _ = self
                    .writer
                    .send_error(
                        id,
                        crate::internal_error(format!("failed to create agent: {err:#}")),
                    )
                    .await?;
                return Ok(());
            }
        };
        attach_terminal_shutdown(&mut session, Arc::clone(&built.capability_router));

        if cwd_override {
            update_forked_working_dir(&store, &forked, session.agent().workdir()).await;
        }
        if parsed.read_only {
            session.restrict_to_read_only();
        }

        let Some(session_lease) = self
            .acquire_session_lease(&mut session, &store, &forked.id, id.clone(), true)
            .await?
        else {
            return Ok(());
        };
        session
            .agent_mut()
            .set_session_async(Arc::clone(&store), &forked.id)
            .await;
        let needs_title_update = forked.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        let initial_cost_micros = forked.cost_micros;
        let title = (!forked.title.is_empty()).then_some(forked.title);
        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id: forked.id,
                session,
                messages,
                permission_rx: built.permission_rx,
                client_router: built.client_router,
                capability_router: built.capability_router,
                needs_title_update,
                title,
                session_lease,
                initial_cost_micros,
                created_at_ms: forked.created_at,
                auto_close_when_idle_detached: false,
            },
            true,
        )
        .await
    }

    async fn handle_session_close(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionCloseParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let hosted = match self.take_session_close_action(&parsed.session_id, parsed.if_last_client)
        {
            Ok(SessionCloseAction::Detach {
                handles,
                remaining_clients,
            }) => {
                handles.detach(self.client_id);
                if let Some(id) = id {
                    let result = serde_json::to_value(SessionCloseResult {
                        closed: false,
                        detached: true,
                        remaining_clients,
                    })?;
                    _ = self.writer.send_result(id, result).await?;
                }
                return Ok(());
            }
            Ok(SessionCloseAction::Close(hosted)) => hosted,
            Ok(SessionCloseAction::NotFound) => {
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
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Close {
            id,
            reply_to: self.writer.clone(),
        };
        if let Err(mpsc::error::SendError(SessionCommand::Close { id, .. })) =
            hosted.handle.cmd_tx.send(cmd)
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
        self.host.retire_task(parsed.session_id, hosted.handle.join);
        Ok(())
    }

    fn take_session_close_action(
        &self,
        session_id: &str,
        if_last_client: bool,
    ) -> std::result::Result<SessionCloseAction, RpcError> {
        let mut guard = lock_unpoisoned(&self.host.state);
        check_session_mutation_access(
            &guard,
            self.client_id,
            session_id,
            RpcError::invalid_params,
        )?;
        let other_clients = guard
            .client_attachments
            .iter()
            .filter(|(cid, attached)| **cid != self.client_id && attached.contains_key(session_id))
            .count();
        if if_last_client && other_clients > 0 {
            if let Some(attached) = guard.client_attachments.get_mut(&self.client_id) {
                attached.remove(session_id);
            }
            return Ok(guard.sessions.get(session_id).map_or(
                SessionCloseAction::NotFound,
                |hosted| SessionCloseAction::Detach {
                    handles: hosted.detach_handles(),
                    remaining_clients: other_clients,
                },
            ));
        }
        let hosted = guard.sessions.remove(session_id);
        for attached in guard.client_attachments.values_mut() {
            attached.remove(session_id);
        }
        Ok(hosted.map_or(SessionCloseAction::NotFound, SessionCloseAction::Close))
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
            reply_to: self.writer.clone(),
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
            reply_to: self.writer.clone(),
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

        if !self
            .ensure_session_mutation_access(
                &parsed.session_id,
                id.clone(),
                RpcError::invalid_params,
            )
            .await?
        {
            return Ok(());
        }

        let content = match parsed
            .prompt
            .into_content_blocks(self.host.config.attachment_max_bytes)
        {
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
            client_id: self.client_id,
            id: id.clone(),
            reply_to: self.writer.clone(),
            user_message: Message::user_blocks(content),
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

        if !self
            .ensure_session_mutation_access(
                &parsed.session_id,
                id.clone(),
                RpcError::invalid_request,
            )
            .await?
        {
            return Ok(());
        }

        let action = match parsed.action.as_deref() {
            None | Some("enqueue") => {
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

                let Some(prompt) = parsed.prompt else {
                    _ = self
                        .writer
                        .send_error(
                            id,
                            RpcError::invalid_params("steering enqueue requires `prompt`"),
                        )
                        .await?;
                    return Ok(());
                };

                let message =
                    match prompt.into_steering_message(self.host.config.attachment_max_bytes) {
                        Ok(message) => message,
                        Err(err) => {
                            _ = self
                                .writer
                                .send_error(id, RpcError::invalid_params(err))
                                .await?;
                            return Ok(());
                        }
                    };

                SteeringAction::Enqueue { message, mode }
            }
            Some("pop_last") => SteeringAction::PopLast,
            Some("promote") => SteeringAction::Promote,
            Some(other) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::invalid_params(format!(
                            "invalid steering action `{other}`: expected `enqueue`, `pop_last`, or `promote`"
                        )),
                    )
                    .await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Steer {
            id: id.clone(),
            reply_to: self.writer.clone(),
            action,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_request)
            .await
    }

    async fn handle_session_rewind(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionRewindParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let restore_files = parsed.restore_files.unwrap_or(true);
        if parsed.files_only && !restore_files {
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params("filesOnly cannot be true when restoreFiles is false"),
                )
                .await?;
            return Ok(());
        }
        let cmd = SessionCommand::Rewind {
            id: id.clone(),
            reply_to: self.writer.clone(),
            turn_index: parsed.turn_index,
            restore_files,
            files_only: parsed.files_only,
            force_overwrite: parsed.force_overwrite,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_compact(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionCompactParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let focus = parsed
            .focus
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let cmd = SessionCommand::Compact {
            client_id: self.client_id,
            id: id.clone(),
            reply_to: self.writer.clone(),
            focus,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_btw(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionBtwParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let prompt = parsed.prompt.trim().to_owned();
        if prompt.is_empty() {
            _ = self
                .writer
                .send_error(id, RpcError::invalid_params("btw prompt must not be empty"))
                .await?;
            return Ok(());
        }
        let btw_id = parsed.btw_id.trim().to_owned();
        if btw_id.is_empty() {
            _ = self
                .writer
                .send_error(id, RpcError::invalid_params("btwId must not be empty"))
                .await?;
            return Ok(());
        }
        let cmd = SessionCommand::Btw {
            client_id: self.client_id,
            id: id.clone(),
            reply_to: self.writer.clone(),
            prompt,
            btw_id,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_detach_task(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionDetachTaskParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::DetachTask {
            id: id.clone(),
            reply_to: self.writer.clone(),
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_context_metadata(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionContextMetadataParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::ContextMetadata {
            id: id.clone(),
            reply_to: self.writer.clone(),
        };
        self.dispatch_session_read_command(&parsed.session_id, id, cmd)
            .await
    }

    async fn handle_session_inject_context(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionInjectContextParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        if parsed.content.trim().is_empty() {
            _ = self
                .writer
                .send_error(id, RpcError::invalid_params("content must not be empty"))
                .await?;
            return Ok(());
        }
        let cmd = SessionCommand::InjectContext {
            id: id.clone(),
            reply_to: self.writer.clone(),
            content: parsed.content,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    async fn handle_session_invoke_plugin_command(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionInvokePluginCommandParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let plugin = parsed.plugin.trim().to_owned();
        if plugin.is_empty() {
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params("plugin name must not be empty"),
                )
                .await?;
            return Ok(());
        }
        let command = parsed.command.trim().trim_start_matches('/').to_owned();
        if command.is_empty() {
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params("command name must not be empty"),
                )
                .await?;
            return Ok(());
        }
        let cmd = SessionCommand::InvokePluginCommand(InvokePluginCommandRequest {
            client_id: self.client_id,
            id: id.clone(),
            reply_to: self.writer.clone(),
            plugin,
            command,
            args: parsed.args,
            render: parsed.render,
        });
        self.dispatch_session_read_command(&parsed.session_id, id, cmd)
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
        let cmd = SessionCommand::CancelSession {
            id: id.clone(),
            reply_to: self.writer.clone(),
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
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
        let target_field = if method == ACP_CANCEL_REQUEST_METHOD {
            "requestId"
        } else {
            "id"
        };
        let Some(target_id) = params.as_ref().and_then(|v| v.get(target_field)).cloned() else {
            return Ok(());
        };
        let guard = lock_unpoisoned(&self.host.state);
        if let Some(attached) = guard.client_attachments.get(&self.client_id) {
            for sid in attached.keys() {
                if let Some(hosted) = guard.sessions.get(sid) {
                    _ = hosted.handle.cmd_tx.send(SessionCommand::CancelRequest {
                        client_id: self.client_id,
                        target_id: target_id.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    async fn build_session_request(
        &self,
        session_id: String,
        cwd: Option<PathBuf>,
        mcp_servers: Vec<AcpMcpServer>,
        read_only: bool,
        untrusted: bool,
    ) -> BuiltSessionRequest {
        self.host
            .build_session_request(
                session_id,
                cwd,
                mcp_servers,
                read_only,
                untrusted,
                Some(InitialClientAttach {
                    client_id: self.client_id,
                    writer: &self.writer,
                    caps: self.client_caps,
                    client_rpc: &self.client_rpc,
                }),
            )
            .await
    }

    async fn acquire_session_lease(
        &mut self,
        session: &mut AcpSession,
        store: &Arc<Mutex<SessionStore>>,
        session_id: &str,
        id: Option<Value>,
        delete_on_err: bool,
    ) -> Result<Option<Option<SessionLease>>> {
        let sid = session_id.to_owned();
        let acquired = with_session_store(store, move |guard| {
            let acquired = guard.acquire_lease(&sid);
            if acquired.is_err() && delete_on_err {
                _ = guard.delete_session(&sid);
            }
            acquired
        })
        .await;
        match acquired {
            Ok(lease) => Ok(Some(lease)),
            Err(err) => {
                session.run_shutdown().await;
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

    async fn finalize_and_register_session(
        &mut self,
        id: Option<Value>,
        reg: SessionRegistration,
        include_session_id: bool,
    ) -> Result<()> {
        let session_id = reg.session_id.clone();
        let (modes_json, config_options_json) = serialize_session_ui_state(&reg.session)?;
        let (command_catalog, available_commands_update) =
            build_session_commands(&reg.session).await;

        let Some(registered) = self
            .host
            .register_session(
                reg,
                command_catalog,
                SessionUiSnapshot {
                    modes_json: modes_json.clone(),
                    config_options_json: config_options_json.clone(),
                    available_commands_update: available_commands_update.clone(),
                },
                Some(InitialClientAttach {
                    client_id: self.client_id,
                    writer: &self.writer,
                    caps: self.client_caps,
                    client_rpc: &self.client_rpc,
                }),
            )
            .await
        else {
            _ = self
                .writer
                .send_error(id, crate::internal_error("session host is shutting down"))
                .await?;
            return Ok(());
        };
        let event_bus = registered.event_bus;

        if let Some(id) = id {
            let result = if include_session_id {
                json!({
                    "sessionId": session_id,
                    "modes": modes_json,
                    "configOptions": config_options_json,
                })
            } else {
                json!({
                    "modes": modes_json,
                    "configOptions": config_options_json,
                })
            };
            _ = self.writer.send_result(id, result).await?;
        }
        _ = event_bus
            .publish_update(&session_id, available_commands_update)
            .await;
        Ok(())
    }

    async fn open_persisted_session(
        &mut self,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
        replay_history: bool,
    ) -> Result<()> {
        let Some(store) = self.host.config.session_store.clone() else {
            return self
                .writer
                .send_error(id, RpcError::method_not_found(method))
                .await
                .map(|_| ());
        };

        let Some(parsed) = self
            .parse_params::<SessionLoadParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let mcp_servers = match validate_cwd_param(parsed.cwd.as_deref())
            .and_then(|()| parse_mcp_servers(parsed.mcp_servers))
        {
            Ok(servers) => servers,
            Err(err) => return self.writer.send_error(id, err).await.map(|_| ()),
        };
        if let Err(err) = ensure_persisted_session_exists(&store, &parsed.session_id).await {
            return self.writer.send_error(id, err).await.map(|_| ());
        }

        // Serialize persisted-session activation per session_id so two concurrent clients loading
        // or resuming the same offline session attach to the same live worker instead of tearing
        // each other down.
        let activation_guard = self
            .host
            .acquire_session_activation_lock(&parsed.session_id)
            .await;
        let open = PersistedSessionOpen {
            session_id: parsed.session_id,
            cwd: parsed.cwd,
            mcp_servers,
            id,
            replay_history,
            untrusted: parsed.untrusted,
        };
        self.open_persisted_session_locked(&store, open, activation_guard)
            .await
    }

    async fn open_persisted_session_locked(
        &mut self,
        store: &Arc<Mutex<SessionStore>>,
        open: PersistedSessionOpen,
        activation_guard: SessionActivationGuard,
    ) -> Result<()> {
        let PersistedSessionOpen {
            session_id,
            cwd: cwd_param,
            mcp_servers,
            id,
            replay_history,
            untrusted,
        } = open;

        // In multi-client daemon mode, if the session is already live, attach to it instead of
        // tearing down the running worker unless an untrusted client requests a live trusted one
        // or an explicit working directory disagrees with the live session's workspace.
        if !self.host.config.single_connection_mode
            && let Some(check) =
                self.lookup_live_session_for_open(&session_id, untrusted, cwd_param.as_deref())
        {
            drop(activation_guard);
            if untrusted && !check.live_untrusted {
                let err = RpcError::invalid_request(format!(
                    "session `{session_id}` is already running as trusted and cannot be opened untrusted"
                ));
                return self.writer.send_error(id, err).await.map(|_| ());
            }
            if let Some((live_cwd, requested_cwd)) = check.cwd_mismatch {
                let err = RpcError::invalid_request(format!(
                    "session `{session_id}` is already running in {live_cwd}, which does not match `{requested_cwd}`"
                ));
                return self.writer.send_error(id, err).await.map(|_| ());
            }
            return self
                .attach_existing_live_session(&session_id, id, replay_history)
                .await;
        }

        self.client_rpc.close_session(&session_id);
        self.host.shutdown_and_await_session(&session_id).await;

        let (record, messages) = match load_persisted_session(store, &session_id).await {
            Ok(loaded) => loaded,
            Err(err) => return self.writer.send_error(id, err).await.map(|_| ()),
        };

        let cwd = cwd_param.or_else(|| {
            let persisted = PathBuf::from(&record.working_dir);
            persisted.is_dir().then_some(persisted)
        });
        let built = self
            .build_session_request(session_id.clone(), cwd, mcp_servers, false, untrusted)
            .await;
        let mut session = match self.host.factory.create_session(built.req).await {
            Ok(session) => session,
            Err(err) => {
                let err = crate::internal_error(format!("failed to create agent: {err:#}"));
                return self.writer.send_error(id, err).await.map(|_| ());
            }
        };
        attach_terminal_shutdown(&mut session, Arc::clone(&built.capability_router));

        let Some(session_lease) = self
            .acquire_session_lease(&mut session, store, &session_id, id.clone(), false)
            .await?
        else {
            return Ok(());
        };
        session
            .agent_mut()
            .set_session_async(Arc::clone(store), &session_id)
            .await;

        if replay_history {
            let tools = Arc::clone(session.agent().tools());
            let workdir = session.agent().workdir().to_path_buf();
            if replay_session_history(&self.writer, &session_id, &tools, &workdir, &messages).await
                == WriteStatus::Closed
            {
                session.run_shutdown().await;
                return Ok(());
            }
        }

        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        let initial_cost_micros = record.cost_micros;
        let title = (!record.title.is_empty()).then_some(record.title);
        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id,
                session,
                messages,
                permission_rx: built.permission_rx,
                client_router: built.client_router,
                capability_router: built.capability_router,
                needs_title_update,
                title,
                session_lease,
                initial_cost_micros,
                created_at_ms: record.created_at,
                auto_close_when_idle_detached: false,
            },
            false,
        )
        .await
    }

    fn lookup_live_session_for_open(
        &self,
        session_id: &str,
        untrusted: bool,
        cwd_param: Option<&Path>,
    ) -> Option<LiveSessionOpenCheck> {
        let mut guard = lock_unpoisoned(&self.host.state);
        guard.sessions.get_mut(session_id).map(|hosted| {
            let live_untrusted = hosted.untrusted;
            let live_workdir = lock_unpoisoned(&hosted.runtime_meta).workdir.clone();
            let cwd_mismatch = cwd_param.and_then(|requested| {
                let live = canonical_workdir(&live_workdir);
                let req = canonical_workdir(requested);
                (live != req).then_some((live, req))
            });
            if (!untrusted || live_untrusted) && cwd_mismatch.is_none() {
                hosted.auto_close_when_idle_detached = false;
            }
            LiveSessionOpenCheck {
                live_untrusted,
                cwd_mismatch,
            }
        })
    }

    async fn attach_existing_live_session(
        &self,
        session_id: &str,
        id: Option<Value>,
        replay_history: bool,
    ) -> Result<()> {
        let replay = if replay_history {
            ReplayMode::Snapshot
        } else {
            ReplayMode::None
        };
        match self
            .host
            .attach_client(AttachClientArgs {
                client_id: self.client_id,
                session_id,
                mode: AttachMode::Interactive,
                replay,
                writer: &self.writer,
                caps: self.client_caps,
                client_rpc: &self.client_rpc,
            })
            .await
        {
            Ok(outcome) => {
                if let Some(id) = id {
                    _ = self
                        .writer
                        .send_result(
                            id,
                            json!({
                                "modes": outcome.modes,
                                "configOptions": outcome.config_options,
                            }),
                        )
                        .await?;
                }
                if !replay_history
                    && let Some(update) = self.host.available_commands_update(session_id)
                {
                    _ = self.writer.send_session_update(session_id, update).await?;
                }
            }
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
            }
        }
        Ok(())
    }

    async fn parse_params<T: DeserializeOwned>(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<T>> {
        parse_required_params(&self.writer, id, params).await
    }

    async fn dispatch_session_command(
        &mut self,
        session_id: &str,
        id: Option<Value>,
        cmd: SessionCommand,
        unknown_err: fn(String) -> RpcError,
    ) -> Result<()> {
        let outcome = {
            let guard = lock_unpoisoned(&self.host.state);
            check_session_mutation_access(&guard, self.client_id, session_id, unknown_err).and_then(
                |()| {
                    if guard
                        .sessions
                        .get(session_id)
                        .is_some_and(|hosted| hosted.handle.cmd_tx.send(cmd).is_ok())
                    {
                        Ok(())
                    } else {
                        Err(unknown_err(format!("unknown session `{session_id}`")))
                    }
                },
            )
        };
        if let Err(err) = outcome {
            _ = self.writer.send_error(id, err).await?;
        }
        Ok(())
    }

    async fn ensure_session_mutation_access(
        &self,
        session_id: &str,
        id: Option<Value>,
        unknown_err: fn(String) -> RpcError,
    ) -> Result<bool> {
        let access = {
            let guard = lock_unpoisoned(&self.host.state);
            check_session_mutation_access(&guard, self.client_id, session_id, unknown_err)
        };
        if let Err(err) = access {
            _ = self.writer.send_error(id, err).await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn dispatch_session_read_command(
        &mut self,
        session_id: &str,
        id: Option<Value>,
        cmd: SessionCommand,
    ) -> Result<()> {
        let sent = {
            let guard = lock_unpoisoned(&self.host.state);
            guard
                .sessions
                .get(session_id)
                .is_some_and(|hosted| hosted.handle.cmd_tx.send(cmd).is_ok())
        };
        if !sent {
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{session_id}`")),
                )
                .await?;
        }
        Ok(())
    }
}

fn validate_cwd_param(cwd: Option<&Path>) -> std::result::Result<(), RpcError> {
    if let Some(dir) = cwd {
        if !dir.is_absolute() {
            let dir_display = dir.display();
            return Err(RpcError::invalid_params(format!(
                "working directory must be an absolute path: {dir_display}"
            )));
        }
        if !dir.is_dir() {
            let dir_display = dir.display();
            return Err(RpcError::invalid_params(format!(
                "working directory does not exist or is not a directory: {dir_display}"
            )));
        }
    }
    Ok(())
}

async fn fork_persisted_session(
    store: &Arc<Mutex<SessionStore>>,
    source_id: &str,
    fork_point: ForkPoint,
) -> std::result::Result<(SessionRecord, Vec<Message>), RpcError> {
    let source_id = source_id.to_owned();
    with_session_store(store, move |guard| {
        let forked = match guard.fork_session(&source_id, fork_point, None) {
            Ok(record) => record,
            Err(SessionError::NotFound { .. }) => {
                return Err(RpcError::invalid_params(format!(
                    "unknown session `{source_id}`"
                )));
            }
            Err(err @ SessionError::InvalidRewindTarget { .. }) => {
                return Err(RpcError::invalid_params(err.to_string()));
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
    })
    .await
}

async fn rollback_forked_session(store: &Arc<Mutex<SessionStore>>, session_id: &str) {
    let rollback_id = session_id.to_owned();
    if let Err(del_err) =
        with_session_store(store, move |guard| guard.delete_session(&rollback_id)).await
    {
        tracing::warn!(
            session_id = %session_id,
            error = %del_err,
            "failed to roll back forked ACP session after factory error"
        );
    }
}

async fn update_forked_working_dir(
    store: &Arc<Mutex<SessionStore>>,
    forked: &SessionRecord,
    workdir: &Path,
) {
    let normalized = canonical_workdir(workdir);
    if normalized != forked.working_dir {
        let id = forked.id.clone();
        if let Err(err) = with_session_store(store, move |guard| {
            guard.update_working_dir(&id, &normalized)
        })
        .await
        {
            tracing::warn!(
                session_id = %forked.id,
                error = %err,
                "failed to update forked ACP session working directory"
            );
        }
    }
}

fn check_session_mutation_access(
    guard: &HostState,
    client_id: ClientId,
    session_id: &str,
    unknown_err: fn(String) -> RpcError,
) -> std::result::Result<(), RpcError> {
    if !guard.sessions.contains_key(session_id) {
        return Err(unknown_err(format!("unknown session `{session_id}`")));
    }
    if guard
        .client_attachments
        .get(&client_id)
        .and_then(|attached| attached.get(session_id))
        == Some(&AttachMode::Observer)
    {
        return Err(RpcError::invalid_request(format!(
            "observer clients cannot mutate session `{session_id}`"
        )));
    }
    Ok(())
}

async fn ensure_persisted_session_exists(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> std::result::Result<(), RpcError> {
    let id = session_id.to_owned();
    match with_session_store(store, move |guard| guard.get_session(&id)).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(RpcError::invalid_params(format!(
            "unknown session `{session_id}`"
        ))),
        Err(err) => Err(crate::internal_error(format!(
            "failed to load session `{session_id}`: {err}"
        ))),
    }
}

async fn load_persisted_session(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> std::result::Result<(SessionRecord, Vec<Message>), RpcError> {
    let id = session_id.to_owned();
    with_session_store(store, move |guard| match guard.get_session(&id) {
        Ok(Some(record)) => guard
            .load_hydrated_active_messages(&id)
            .map(|messages| (record, messages))
            .map_err(|err| {
                crate::internal_error(format!("failed to load messages for session `{id}`: {err}"))
            }),
        Ok(None) => Err(RpcError::invalid_params(format!("unknown session `{id}`"))),
        Err(err) => Err(crate::internal_error(format!(
            "failed to load session `{id}`: {err}"
        ))),
    })
    .await
}
