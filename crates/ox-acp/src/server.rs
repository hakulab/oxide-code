//! ACP JSON-RPC 2.0 stdio server loop, session lifecycle, and streaming update emitter.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt as _;
use jiff::Timestamp;
use ox_core::agent::{
    AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, RunOptions,
};
use ox_core::client::{StopReason, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::permissions::{PermissionDecisionScope, SessionMode, SessionPermissionCache};
use ox_core::session::{
    ForkPoint, SessionError, SessionListCursor, SessionRecord, SessionStore, generate_session_id,
};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolRegistry};
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, LineReader, Notification as RpcNotification, Request as RpcRequest,
    Response as RpcResponse, RpcError,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::config::{
    SessionConfigOption, apply_config_option, apply_session_mode, build_config_options,
    build_mode_state,
};
use crate::permissions::{
    PendingAcpPermission, classify_tool_kind, format_tool_title, permission_channel,
};
use crate::prompt::PromptInput;
use crate::updates::{
    ToolResultUpdate, build_prompt_response_usage, build_tool_result_updates, build_usage_update,
    extract_tool_locations,
};
use crate::{AcpServerConfig, AcpSession, AcpSessionRequest};

const ACP_PROTOCOL_VERSION: u32 = 1;
const CANCEL_REQUEST_UNDERSCORE_METHOD: &str = "$/cancel_request";
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_ACP_SESSION_TITLE: &str = "ACP session";
const DEFAULT_SESSION_LIST_PAGE_SIZE: usize = 50;
const MAX_TITLE_CHARS: usize = 60;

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
    let mut server = Server {
        reader: LineReader::new(reader),
        writer,
        output_closed: false,
        attachment_max_bytes: config.attachment_max_bytes,
        session_store: config.session_store,
        factory,
        sessions: HashMap::new(),
        client_session_caps: ClientSessionCapabilities::default(),
        next_perm_request_id: 1,
    };
    server.run().await
}

struct SessionState {
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: Option<mpsc::UnboundedReceiver<PendingAcpPermission>>,
    permission_cache: Arc<SessionPermissionCache>,
    cumulative_usage: Usage,
    needs_title_update: bool,
}

struct InFlightToolCall {
    title: String,
    arguments: Value,
}

struct ToolCallStartInput<'a> {
    call_id: &'a str,
    name: &'a str,
    summary: Option<&'a str>,
    arguments: Value,
}

struct ToolCallStart<'a> {
    call_id: &'a str,
    name: &'a str,
    kind: &'a str,
    title: &'a str,
    arguments: Value,
    locations: Vec<Value>,
}

#[derive(Debug, Default, Clone, Copy)]
struct ClientSessionCapabilities {
    compaction: bool,
    notices: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStatus {
    Written,
    Closed,
}

struct Server<R, W, F> {
    reader: LineReader<R>,
    writer: W,
    output_closed: bool,
    attachment_max_bytes: usize,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    factory: F,
    sessions: HashMap<String, SessionState>,
    client_session_caps: ClientSessionCapabilities,
    next_perm_request_id: u64,
}

impl<R, W, F, Fut> Server<R, W, F>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    async fn run(&mut self) -> Result<()> {
        while !self.output_closed
            && let Some(line) = self.reader.read_line().await?
        {
            if self.handle_line(&line).await? {
                break;
            }
        }
        Ok(())
    }

    async fn handle_line(&mut self, line: &str) -> Result<bool> {
        if ox_jsonrpc::is_response_frame(line) {
            tracing::debug!("ignoring stray JSON-RPC response frame outside active prompt");
            return Ok(self.output_closed);
        }

        let Some(req) = self.parse_request(line).await? else {
            return Ok(self.output_closed);
        };

        match req.method.as_str() {
            "initialize" => {
                self.handle_initialize(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/new" => {
                self.handle_session_new(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/list" => {
                self.handle_session_list(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/load" => {
                self.handle_session_load(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/resume" => {
                self.handle_session_resume(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/fork" => {
                self.handle_session_fork(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/close" => {
                self.handle_session_close(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/set_mode" => {
                self.handle_session_set_mode(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            "session/set_config_option" => {
                self.handle_session_set_config_option(req.id, req.params)
                    .await?;
                Ok(self.output_closed)
            }

            "session/prompt" => self.handle_session_prompt(req.id, req.params).await,

            "session/cancel" => {
                self.handle_session_cancel(req.id, req.params).await?;
                Ok(self.output_closed)
            }

            CANCEL_REQUEST_UNDERSCORE_METHOD | CANCEL_REQUEST_METHOD => {
                if let Some(id) = req.id {
                    _ = self.write_result(id, json!({})).await?;
                }
                Ok(self.output_closed)
            }

            "shutdown" => {
                self.handle_shutdown(req.id).await?;
                Ok(true)
            }

            other => {
                _ = self
                    .write_error(req.id, RpcError::method_not_found(other))
                    .await?;
                Ok(self.output_closed)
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
                },
                "authMethods": [],
            });
            _ = self.write_result(id, result).await?;
        }
        Ok(())
    }

    async fn handle_session_new(&mut self, id: Option<Value>, params: Option<Value>) -> Result<()> {
        let parsed: SessionNewParams =
            match ox_jsonrpc::parse_optional_params("session/new", params.unwrap_or(Value::Null)) {
                Ok(parsed) => parsed,
                Err(err) => {
                    _ = self.write_error(id, err).await?;
                    return Ok(());
                }
            };

        let session_id = generate_session_id();
        let (permission_handler, permission_rx) = permission_channel();
        let permission_cache = permission_handler.session_cache();
        let req = AcpSessionRequest {
            session_id: session_id.clone(),
            cwd: parsed.cwd,
            permission_handler,
        };
        let mut session = match (self.factory)(req).await {
            Ok(session) => session,
            Err(err) => {
                _ = self
                    .write_error(
                        id,
                        RpcError::internal_error(format!("failed to create agent: {err}")),
                    )
                    .await?;
                return Ok(());
            }
        };

        if let Some(store) = self.session_store.clone() {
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
                    .write_error(
                        id,
                        RpcError::internal_error(format!("failed to persist session: {err}")),
                    )
                    .await?;
                return Ok(());
            }
            session.agent_mut().set_session(store, &session_id);
        } else {
            session.agent_mut().set_session_id(&session_id);
        }
        let modes = build_mode_state(session.agent());
        let config_options = build_config_options(&session);
        self.sessions.insert(
            session_id.clone(),
            SessionState {
                session,
                messages: Vec::new(),
                permission_rx: Some(permission_rx),
                permission_cache,
                cumulative_usage: Usage::default(),
                needs_title_update: true,
            },
        );

        if let Some(id) = id {
            _ = self
                .write_result(
                    id,
                    json!({
                        "sessionId": session_id,
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
        Ok(())
    }

    async fn handle_session_list(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.session_store.clone() else {
            _ = self
                .write_error(id, RpcError::method_not_found("session/list"))
                .await?;
            return Ok(());
        };

        let parsed: SessionListParams = match ox_jsonrpc::parse_optional_params(
            "session/list",
            params.unwrap_or(Value::Null),
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                _ = self.write_error(id, err).await?;
                return Ok(());
            }
        };

        let cursor = if let Some(token) = parsed.cursor.as_deref() {
            let Some(decoded) = SessionListCursor::decode(token) else {
                _ = self
                    .write_error(id, RpcError::invalid_params("invalid session list cursor"))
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
        );
        let page = match listed {
            Ok(page) => page,
            Err(err) => {
                _ = self
                    .write_error(
                        id,
                        RpcError::internal_error(format!("failed to list sessions: {err}")),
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
            _ = self.write_result(id, value).await?;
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
                .write_error(id, RpcError::method_not_found(method))
                .await?;
            return Ok(());
        };

        let Some(parsed) = self
            .parse_params::<SessionLoadParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let (record, messages) = match load_persisted_session(&store, &parsed.session_id) {
            Ok(loaded) => loaded,
            Err(err) => {
                _ = self.write_error(id, err).await?;
                return Ok(());
            }
        };

        let cwd = parsed.cwd.or_else(|| {
            let persisted = PathBuf::from(&record.working_dir);
            persisted.is_dir().then_some(persisted)
        });
        let (permission_handler, permission_rx) = permission_channel();
        let permission_cache = permission_handler.session_cache();
        let req = AcpSessionRequest {
            session_id: parsed.session_id.clone(),
            cwd,
            permission_handler,
        };
        let mut session = match (self.factory)(req).await {
            Ok(session) => session,
            Err(err) => {
                _ = self
                    .write_error(
                        id,
                        RpcError::internal_error(format!("failed to create agent: {err}")),
                    )
                    .await?;
                return Ok(());
            }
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
        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.sessions.insert(
            parsed.session_id,
            SessionState {
                session,
                messages,
                permission_rx: Some(permission_rx),
                permission_cache,
                cumulative_usage: Usage::default(),
                needs_title_update,
            },
        );

        if let Some(id) = id {
            _ = self
                .write_result(
                    id,
                    json!({
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
        Ok(())
    }

    async fn handle_session_fork(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(store) = self.session_store.clone() else {
            _ = self
                .write_error(id, RpcError::method_not_found("session/fork"))
                .await?;
            return Ok(());
        };

        let Some(parsed) = self
            .parse_params::<SessionLoadParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let (forked, messages) = match fork_persisted_session(&store, &parsed.session_id) {
            Ok(loaded) => loaded,
            Err(err) => {
                _ = self.write_error(id, err).await?;
                return Ok(());
            }
        };

        let cwd_override = parsed.cwd.is_some();
        let cwd = parsed.cwd.or_else(|| {
            let persisted = PathBuf::from(&forked.working_dir);
            persisted.is_dir().then_some(persisted)
        });
        let (permission_handler, permission_rx) = permission_channel();
        let permission_cache = permission_handler.session_cache();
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
                    .write_error(
                        id,
                        RpcError::internal_error(format!("failed to create agent: {err}")),
                    )
                    .await?;
                return Ok(());
            }
        };

        if cwd_override {
            let workdir = canonical_workdir(session.agent().workdir());
            if workdir != forked.working_dir
                && let Err(err) = lock_unpoisoned(&store).update_working_dir(&forked.id, &workdir)
            {
                tracing::warn!(
                    session_id = %forked.id,
                    error = %err,
                    "failed to update working_dir for forked ACP session"
                );
            }
        }

        session
            .agent_mut()
            .set_session(Arc::clone(&store), &forked.id);
        let modes = build_mode_state(session.agent());
        let config_options = build_config_options(&session);
        let needs_title_update = forked.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.sessions.insert(
            forked.id.clone(),
            SessionState {
                session,
                messages,
                permission_rx: Some(permission_rx),
                permission_cache,
                cumulative_usage: Usage::default(),
                needs_title_update,
            },
        );

        if let Some(id) = id {
            _ = self
                .write_result(
                    id,
                    json!({
                        "sessionId": forked.id,
                        "modes": modes,
                        "configOptions": config_options,
                    }),
                )
                .await?;
        }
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

        let Some(state) = self.sessions.remove(&parsed.session_id) else {
            let session_id = &parsed.session_id;
            _ = self
                .write_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{session_id}`")),
                )
                .await?;
            return Ok(());
        };

        state.session.agent().run_session_end_hooks().await;
        drop(state);

        if let Some(id) = id {
            _ = self.write_result(id, json!({})).await?;
        }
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

        let Some(state) = self.sessions.get_mut(&parsed.session_id) else {
            _ = self
                .write_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
                )
                .await?;
            return Ok(());
        };

        let outcome = match apply_session_mode(state.session.agent_mut(), &parsed.mode_id) {
            Ok(outcome) => outcome,
            Err(err) => {
                _ = self.write_error(id, err).await?;
                return Ok(());
            }
        };
        let config_options = outcome
            .changed
            .then(|| build_config_options(&state.session));

        if let Some(config_options) = config_options {
            if self
                .write_current_mode_update(&parsed.session_id, outcome.mode)
                .await?
                == WriteStatus::Closed
            {
                return Ok(());
            }
            if self
                .write_config_option_update(&parsed.session_id, &config_options)
                .await?
                == WriteStatus::Closed
            {
                return Ok(());
            }
        }

        if let Some(id) = id {
            _ = self.write_result(id, json!({})).await?;
        }
        Ok(())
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

        let Some(state) = self.sessions.get_mut(&parsed.session_id) else {
            _ = self
                .write_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
                )
                .await?;
            return Ok(());
        };

        let outcome =
            match apply_config_option(&mut state.session, &parsed.config_id, &parsed.value) {
                Ok(outcome) => outcome,
                Err(err) => {
                    _ = self.write_error(id, err).await?;
                    return Ok(());
                }
            };
        let config_options = build_config_options(&state.session);

        if let Some(mode) = outcome.mode_changed
            && self
                .write_current_mode_update(&parsed.session_id, mode)
                .await?
                == WriteStatus::Closed
        {
            return Ok(());
        }
        if outcome.changed
            && self
                .write_config_option_update(&parsed.session_id, &config_options)
                .await?
                == WriteStatus::Closed
        {
            return Ok(());
        }

        if let Some(id) = id {
            _ = self
                .write_result(id, json!({ "configOptions": config_options }))
                .await?;
        }
        Ok(())
    }

    async fn handle_session_prompt(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<bool> {
        let Some(PreparedPromptTurn {
            session_id,
            user_message,
            turn_messages,
            pre_turn_len,
        }) = self.prepare_prompt_turn(id.as_ref(), params).await?
        else {
            return Ok(self.output_closed);
        };

        let cancel = CancellationToken::new();
        let (stream, tools, mut permission_rx, session_end_count_before) = {
            let state = self
                .sessions
                .get_mut(&session_id)
                .expect("session verified by prepare_prompt_turn");
            state.session.activate();
            let tools = Arc::clone(state.session.agent().tools());
            let permission_rx = state
                .permission_rx
                .take()
                .expect("session permission_rx present between prompts");
            let session_end_count_before = state.session.agent().session_end_hook_count();
            let stream = state.session.agent().run(
                turn_messages,
                RunOptions::default().with_cancel(cancel.clone()),
            );
            (stream, tools, permission_rx, session_end_count_before)
        };

        let outcome = self
            .drive_prompt_stream(
                &session_id,
                id.as_ref(),
                &tools,
                stream,
                &mut permission_rx,
                cancel,
            )
            .await;

        while let Ok(stale) = permission_rx.try_recv() {
            stale.respond(PermissionDecision::Deny);
        }

        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.permission_rx = Some(permission_rx);
        }

        match outcome? {
            PromptOutcome::Error {
                message,
                compacted,
                saw_assistant_output,
            } => {
                if compacted {
                    self.reload_session_messages(&session_id, user_message);
                } else if saw_assistant_output {
                    self.persist_submitted_user_message(&session_id, user_message);
                }
                _ = self
                    .write_error(id, RpcError::internal_error(message))
                    .await?;
                Ok(self.output_closed)
            }
            PromptOutcome::Done(done) => {
                self.finish_prompt_turn(
                    id,
                    &session_id,
                    pre_turn_len,
                    session_end_count_before,
                    user_message,
                    done,
                )
                .await
            }
        }
    }

    async fn finish_prompt_turn(
        &mut self,
        id: Option<Value>,
        session_id: &str,
        pre_turn_len: usize,
        session_end_count_before: u64,
        user_message: Message,
        done: CompletedPromptTurn,
    ) -> Result<bool> {
        let CompletedPromptTurn {
            stop_reason,
            final_messages,
            turn_usage,
            compacted,
            control,
        } = done;

        if let Some(updated) = final_messages {
            let persist_err = self.session_store.as_ref().and_then(|store| {
                lock_unpoisoned(store)
                    .append_turn_messages(session_id, &updated, pre_turn_len, compacted)
                    .err()
            });
            if let Some(err) = persist_err {
                if stop_reason == "cancelled" || matches!(control, LoopControl::OutputClosed) {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %err,
                        "failed to persist ACP turn messages"
                    );
                } else {
                    if self
                        .write_error(
                            id,
                            RpcError::internal_error(format!(
                                "failed to persist turn messages: {err}"
                            )),
                        )
                        .await?
                        == WriteStatus::Closed
                    {
                        return Ok(true);
                    }
                    return self
                        .finish_loop_control(session_id, session_end_count_before, control)
                        .await;
                }
            }
            self.maybe_update_session_title(session_id, &user_message);
            if let Some(session) = self.sessions.get_mut(session_id) {
                session.messages = updated;
            }
        } else if compacted {
            self.reload_session_messages(session_id, user_message);
        } else {
            self.persist_submitted_user_message(session_id, user_message);
        }

        if matches!(control, LoopControl::OutputClosed) {
            return Ok(true);
        }

        if let Some(id) = id {
            let mut result = json!({ "stopReason": stop_reason });
            if let Some(usage) = turn_usage {
                result["usage"] = build_prompt_response_usage(usage);
            }
            if self.write_result(id, result).await? == WriteStatus::Closed {
                return Ok(true);
            }
        }

        self.finish_loop_control(session_id, session_end_count_before, control)
            .await
    }

    async fn finish_loop_control(
        &mut self,
        session_id: &str,
        session_end_count_before: u64,
        control: LoopControl,
    ) -> Result<bool> {
        match control {
            LoopControl::Continue => Ok(self.output_closed),
            LoopControl::Eof | LoopControl::OutputClosed => Ok(true),
            LoopControl::Close(close_id) => {
                if let Some(state) = self.sessions.remove(session_id) {
                    if state.session.agent().session_end_hook_count() == session_end_count_before {
                        state.session.agent().run_session_end_hooks().await;
                    }
                    drop(state);
                }
                if let Some(cid) = close_id {
                    _ = self.write_result(cid, json!({})).await?;
                }
                Ok(self.output_closed)
            }
            LoopControl::Shutdown(shutdown_id) => {
                if let Some(sid) = shutdown_id {
                    _ = self.write_result(sid, json!({})).await?;
                }
                Ok(true)
            }
        }
    }

    fn persist_submitted_user_message(&mut self, session_id: &str, user_message: Message) {
        if let Some(store) = &self.session_store
            && let Err(err) = lock_unpoisoned(store).append_message(session_id, &user_message)
        {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to persist ACP prompt message"
            );
        }
        self.maybe_update_session_title(session_id, &user_message);
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.messages.push(user_message);
        }
    }

    fn maybe_update_session_title(&mut self, session_id: &str, user_message: &Message) {
        let needs_update = self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.needs_title_update);
        if !needs_update {
            return;
        }
        let Some(title) = derive_prompt_title(user_message) else {
            return;
        };
        if let Some(store) = &self.session_store
            && let Err(err) = lock_unpoisoned(store).update_title(session_id, &title)
        {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to update ACP session title"
            );
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.needs_title_update = false;
        }
    }

    fn reload_session_messages(&mut self, session_id: &str, user_message: Message) {
        self.maybe_update_session_title(session_id, &user_message);
        let reloaded = self
            .session_store
            .as_ref()
            .map(|store| lock_unpoisoned(store).load_hydrated_active_messages(session_id));
        match reloaded {
            Some(Ok(messages)) => {
                if let Some(session) = self.sessions.get_mut(session_id) {
                    session.messages = messages;
                }
                return;
            }
            Some(Err(err)) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to reload ACP session messages after compaction"
                );
            }
            None => {}
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.messages.push(user_message);
        }
    }

    async fn handle_session_cancel(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        if id.is_none() {
            return Ok(());
        }

        let Some(parsed) = self
            .parse_params::<SessionCancelParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if !self.sessions.contains_key(&parsed.session_id) {
            _ = self
                .write_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
                )
                .await?;
            return Ok(());
        }

        if let Some(id) = id {
            _ = self.write_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn handle_shutdown(&mut self, id: Option<Value>) -> Result<()> {
        if let Some(id) = id {
            _ = self.write_result(id, json!({})).await?;
        }
        Ok(())
    }

    async fn prepare_prompt_turn(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<PreparedPromptTurn>> {
        let Some(parsed) = self.parse_params::<SessionPromptParams>(id, params).await? else {
            return Ok(None);
        };

        if !self.sessions.contains_key(&parsed.session_id) {
            _ = self
                .write_error(
                    id.cloned(),
                    RpcError::invalid_params(format!("unknown session `{}`", parsed.session_id)),
                )
                .await?;
            return Ok(None);
        }

        let content = match parsed.prompt.into_content_blocks(self.attachment_max_bytes) {
            Ok(content) => content,
            Err(err) => {
                _ = self
                    .write_error(id.cloned(), RpcError::invalid_params(err))
                    .await?;
                return Ok(None);
            }
        };

        let user_message = Message {
            role: Role::User,
            content,
        };
        let session = self
            .sessions
            .get(&parsed.session_id)
            .expect("session verified above");
        let pre_turn_len = session.messages.len();
        let mut turn_messages = Vec::with_capacity(pre_turn_len + 1);
        turn_messages.extend(session.messages.iter().cloned());
        turn_messages.push(user_message.clone());

        Ok(Some(PreparedPromptTurn {
            session_id: parsed.session_id,
            user_message,
            turn_messages,
            pre_turn_len,
        }))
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
                        self.write_text_chunk(session_id, "user_message_chunk", text)
                            .await?
                    }

                    (
                        Role::User,
                        ContentBlock::Attachment {
                            media_type,
                            filename,
                            source,
                        },
                    ) => {
                        self.write_user_attachment_chunk(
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
                            "tool",
                            in_flight.as_ref().map(|t| &t.arguments),
                            content,
                            *is_error,
                            None,
                            workdir,
                        );
                        self.write_tool_call_result(
                            session_id, call_id, &title, content, *is_error, update,
                        )
                        .await?
                    }

                    (Role::Assistant, ContentBlock::Text { text }) => {
                        self.write_text_chunk(session_id, "agent_message_chunk", text)
                            .await?
                    }

                    (Role::Assistant, ContentBlock::Reasoning { text, .. }) => {
                        self.write_text_chunk(session_id, "agent_thought_chunk", text)
                            .await?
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
                        self.record_and_write_tool_call_start(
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
                        .await?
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

    async fn write_user_attachment_chunk(
        &mut self,
        session_id: &str,
        media_type: &str,
        filename: Option<&str>,
        source: &AttachmentSource,
    ) -> Result<WriteStatus> {
        let AttachmentSource::Base64 { data } = source else {
            return Ok(WriteStatus::Written);
        };
        let content = if media_type.starts_with("image/") {
            json!({
                "type": "image",
                "data": data,
                "mimeType": media_type,
            })
        } else if media_type.starts_with("audio/") {
            json!({
                "type": "audio",
                "data": data,
                "mimeType": media_type,
            })
        } else {
            let name = filename
                .map(|name| name.trim_start_matches('/'))
                .filter(|name| !name.is_empty())
                .unwrap_or("attachment");
            let encoded = percent_encode_uri_path(name);
            json!({
                "type": "resource",
                "resource": {
                    "uri": format!("file:///{encoded}"),
                    "mimeType": media_type,
                    "blob": data,
                },
            })
        };
        self.write_session_update(
            session_id,
            json!({
                "sessionUpdate": "user_message_chunk",
                "content": content,
            }),
        )
        .await
    }

    async fn drive_prompt_stream(
        &mut self,
        session_id: &str,
        prompt_id: Option<&Value>,
        tools: &ToolRegistry,
        mut stream: AgentEventStream,
        perm_rx: &mut mpsc::UnboundedReceiver<PendingAcpPermission>,
        cancel: CancellationToken,
    ) -> Result<PromptOutcome> {
        let mut pending_permissions: HashMap<String, PendingAcpPermission> = HashMap::new();
        let mut tool_calls: HashMap<String, InFlightToolCall> = HashMap::new();
        let mut compacted = false;
        let mut saw_assistant_output = false;
        let mut turn_usage = Usage::default();
        let mut saw_turn_usage = false;

        let cancel_control = loop {
            tokio::select! {
                biased;

                event = stream.next() => {
                    let Some(event) = event else {
                        deny_all_pending(&mut pending_permissions);
                        return Ok(PromptOutcome::Done(CompletedPromptTurn {
                            stop_reason: "end_turn",
                            final_messages: None,
                            turn_usage: saw_turn_usage.then_some(turn_usage),
                            compacted,
                            control: LoopControl::Continue,
                        }));
                    };

                    match event {
                        AgentEvent::Done { reason, messages, .. } => {
                            deny_all_pending(&mut pending_permissions);
                            return Ok(PromptOutcome::Done(CompletedPromptTurn {
                                stop_reason: map_stop_reason(&reason),
                                final_messages: Some(messages),
                                turn_usage: saw_turn_usage.then_some(turn_usage),
                                compacted,
                                control: LoopControl::Continue,
                            }));
                        }

                        AgentEvent::Error(message) => {
                            deny_all_pending(&mut pending_permissions);
                            return Ok(PromptOutcome::Error {
                                message,
                                compacted,
                                saw_assistant_output,
                            });
                        }

                        AgentEvent::TurnUsage(usage) => {
                            turn_usage += usage;
                            saw_turn_usage = true;
                            if self.write_usage_update(session_id, usage).await?
                                == WriteStatus::Closed
                            {
                                break LoopControl::OutputClosed;
                            }
                        }

                        other => {
                            compacted |= matches!(other, AgentEvent::Compacted { .. });
                            saw_assistant_output |= is_assistant_output(&other);
                            if self
                                .write_agent_update(session_id, tools, &mut tool_calls, other)
                                .await?
                                == WriteStatus::Closed
                            {
                                break LoopControl::OutputClosed;
                            }
                        }
                    }
                }

                Some(pending) = perm_rx.recv() => {
                    if self
                        .send_permission_request(session_id, pending, &mut pending_permissions)
                        .await?
                        == WriteStatus::Closed
                    {
                        break LoopControl::OutputClosed;
                    }
                }

                line = self.reader.read_line() => {
                    let Some(line) = line? else {
                        break LoopControl::Eof;
                    };
                    match self
                        .handle_in_flight_line(&line, session_id, prompt_id, &mut pending_permissions)
                        .await?
                    {
                        InFlightAction::Continue => {}
                        InFlightAction::Cancel => break LoopControl::Continue,
                        InFlightAction::Close(cid) => break LoopControl::Close(cid),
                        InFlightAction::Shutdown(sid) => break LoopControl::Shutdown(sid),
                        InFlightAction::OutputClosed => break LoopControl::OutputClosed,
                    }
                }
            }
        };

        Ok(cancel_and_drain(
            &cancel,
            &mut pending_permissions,
            &mut stream,
            perm_rx,
            saw_turn_usage.then_some(turn_usage),
            compacted,
            cancel_control,
        )
        .await)
    }

    async fn send_permission_request(
        &mut self,
        session_id: &str,
        pending: PendingAcpPermission,
        pending_permissions: &mut HashMap<String, PendingAcpPermission>,
    ) -> Result<WriteStatus> {
        if pending.is_cancelled() {
            return Ok(WriteStatus::Written);
        }

        if let Some(state) = self.sessions.get(session_id)
            && let Some(cached) = state
                .permission_cache
                .lookup(&pending.as_permission_request())
        {
            pending.respond(cached);
            return Ok(WriteStatus::Written);
        }

        let req_id = format!("ox-perm-{}", self.next_perm_request_id);
        self.next_perm_request_id += 1;

        let tool_call_id = pending
            .tool_call_id
            .clone()
            .unwrap_or_else(|| req_id.clone());
        let title = format_tool_title(&pending.tool_name, pending.summary.as_deref());
        let kind = classify_tool_kind(&pending.tool_name, pending.read_only);
        let locations =
            extract_tool_locations(&pending.arguments, &self.session_workdir(session_id));

        let mut tool_call = json!({
            "toolCallId": tool_call_id,
            "title": title,
            "kind": kind,
            "status": "pending",
            "rawInput": pending.arguments,
        });
        if !locations.is_empty() {
            tool_call["locations"] = Value::Array(locations);
        }
        if let Some(reason) = pending
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            tool_call["content"] = json!([{
                "type": "content",
                "content": { "type": "text", "text": reason },
            }]);
        }

        let options =
            build_permission_options(&pending.tool_name, pending.cache_target.is_cacheable());
        let rpc_req = RpcRequest::new(
            req_id.clone(),
            "session/request_permission",
            json!({
                "sessionId": session_id,
                "toolCall": tool_call,
                "options": options,
            }),
        );

        let status = self.write_wire_message(&rpc_req).await?;
        if status == WriteStatus::Closed {
            pending.respond(PermissionDecision::Deny);
            return Ok(WriteStatus::Closed);
        }

        pending_permissions.insert(req_id, pending);
        Ok(WriteStatus::Written)
    }

    async fn write_usage_update(&mut self, session_id: &str, usage: Usage) -> Result<WriteStatus> {
        let Some((cumulative_usage, context_window, pricing)) =
            self.sessions.get_mut(session_id).map(|state| {
                state.cumulative_usage += usage;
                let config = state.session.agent().config();
                (
                    state.cumulative_usage,
                    config.context_window,
                    config.pricing,
                )
            })
        else {
            return Ok(WriteStatus::Written);
        };
        let update = build_usage_update(usage, cumulative_usage, context_window, pricing);
        self.write_session_update(session_id, update).await
    }

    async fn write_agent_update(
        &mut self,
        session_id: &str,
        tools: &ToolRegistry,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        event: AgentEvent,
    ) -> Result<WriteStatus> {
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
                id,
                name,
                arguments,
                summary,
            } => {
                let workdir = self.session_workdir(session_id);
                self.record_and_write_tool_call_start(
                    session_id,
                    tools,
                    &workdir,
                    tool_calls,
                    ToolCallStartInput {
                        call_id: &id,
                        name: &name,
                        summary: summary.as_deref(),
                        arguments,
                    },
                )
                .await
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
                display,
            } => {
                let in_flight = tool_calls.remove(&call_id);
                let title = in_flight
                    .as_ref()
                    .map_or_else(|| format_tool_title(&name, None), |t| t.title.clone());
                let workdir = self.session_workdir(session_id);
                let update = build_tool_result_updates(
                    &name,
                    in_flight.as_ref().map(|t| &t.arguments),
                    &content,
                    is_error,
                    display,
                    &workdir,
                );
                self.write_tool_call_result(
                    session_id, &call_id, &title, &content, is_error, update,
                )
                .await
            }

            AgentEvent::Compacting {
                attempt,
                max_attempts,
            } => {
                self.write_compacting(session_id, attempt, max_attempts)
                    .await
            }

            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
                ..
            } => {
                self.write_compacted(
                    session_id,
                    before_messages,
                    after_messages,
                    summary_chars,
                    trigger,
                )
                .await
            }

            AgentEvent::CompactionFailed { error, attempts } => {
                self.write_compaction_failed(session_id, &error, attempts)
                    .await
            }

            AgentEvent::CompactionWarning(warning) => {
                self.write_compaction_warning(session_id, &warning).await
            }

            AgentEvent::SessionModeChanged(mode) => {
                self.write_mode_and_config_updates(session_id, mode).await
            }

            AgentEvent::TurnUsage(_)
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::Done { .. }
            | AgentEvent::Error(_) => Ok(WriteStatus::Written),
        }
    }

    async fn write_mode_and_config_updates(
        &mut self,
        session_id: &str,
        mode: SessionMode,
    ) -> Result<WriteStatus> {
        if self.write_current_mode_update(session_id, mode).await? == WriteStatus::Closed {
            return Ok(WriteStatus::Closed);
        }
        let config_options = self
            .sessions
            .get(session_id)
            .map(|state| build_config_options(&state.session));
        if let Some(config_options) = config_options {
            self.write_config_option_update(session_id, &config_options)
                .await
        } else {
            Ok(WriteStatus::Written)
        }
    }

    async fn handle_in_flight_line(
        &mut self,
        line: &str,
        session_id: &str,
        prompt_id: Option<&Value>,
        pending_permissions: &mut HashMap<String, PendingAcpPermission>,
    ) -> Result<InFlightAction> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                let err_resp = RpcResponse::err(
                    Value::Null,
                    RpcError::parse_error(format!("invalid JSON-RPC request: {err}")),
                );
                return Ok(
                    if self.write_wire_message(&err_resp).await? == WriteStatus::Closed {
                        InFlightAction::OutputClosed
                    } else {
                        InFlightAction::Continue
                    },
                );
            }
        };

        if value.get("method").is_none()
            && value.get("id").is_some()
            && (value.get("result").is_some() || value.get("error").is_some())
        {
            self.handle_in_flight_permission_response(session_id, value, pending_permissions);
            return Ok(InFlightAction::Continue);
        }

        let Some(req) = self.parse_request_value(value).await? else {
            return Ok(if self.output_closed {
                InFlightAction::OutputClosed
            } else {
                InFlightAction::Continue
            });
        };

        if req.method == "session/cancel" && is_cancel_for(req.params.as_ref(), session_id) {
            if let Some(cancel_id) = req.id
                && self.write_result(cancel_id, json!({})).await? == WriteStatus::Closed
            {
                return Ok(InFlightAction::OutputClosed);
            }
            return Ok(InFlightAction::Cancel);
        }

        if req.method == CANCEL_REQUEST_UNDERSCORE_METHOD || req.method == CANCEL_REQUEST_METHOD {
            if let Some(cancel_id) = req.id
                && self.write_result(cancel_id, json!({})).await? == WriteStatus::Closed
            {
                return Ok(InFlightAction::OutputClosed);
            }
            let target_field = if req.method == CANCEL_REQUEST_UNDERSCORE_METHOD {
                "requestId"
            } else {
                "id"
            };
            if is_request_cancel_for(req.params.as_ref(), target_field, prompt_id) {
                return Ok(InFlightAction::Cancel);
            }
            return Ok(InFlightAction::Continue);
        }

        match req.method.as_str() {
            "session/close" => {
                return self
                    .handle_in_flight_close(req.id, req.params, session_id)
                    .await;
            }

            "session/set_mode" => {
                self.handle_session_set_mode(req.id, req.params).await?;
                return Ok(self.in_flight_status());
            }

            "session/set_config_option" => {
                self.handle_session_set_config_option(req.id, req.params)
                    .await?;
                return Ok(self.in_flight_status());
            }

            "shutdown" => return Ok(InFlightAction::Shutdown(req.id)),

            _ => {}
        }

        if self
            .write_error(
                req.id,
                RpcError::invalid_request(format!(
                    "cannot handle `{}` while a prompt is in flight",
                    req.method
                )),
            )
            .await?
            == WriteStatus::Closed
        {
            return Ok(InFlightAction::OutputClosed);
        }

        Ok(InFlightAction::Continue)
    }

    fn handle_in_flight_permission_response(
        &self,
        session_id: &str,
        value: Value,
        pending_permissions: &mut HashMap<String, PendingAcpPermission>,
    ) {
        match serde_json::from_value::<RpcResponse>(value) {
            Ok(resp) => {
                if let Some(id_str) = resp.id.as_str()
                    && let Some(pending) = pending_permissions.remove(id_str)
                {
                    let (decision, scope) = parse_permission_decision(&resp);
                    if scope == PermissionDecisionScope::Session
                        && let Some(state) = self.sessions.get(session_id)
                    {
                        _ = state
                            .permission_cache
                            .record(&pending.as_permission_request(), decision);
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

    async fn handle_in_flight_close(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
        active_session_id: &str,
    ) -> Result<InFlightAction> {
        let Some(parsed) = self
            .parse_params::<SessionCancelParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(self.in_flight_status());
        };
        if parsed.session_id == active_session_id {
            return Ok(InFlightAction::Close(id));
        }
        if self
            .write_error(
                id,
                RpcError::invalid_request(
                    "cannot handle `session/close` for another session while a prompt is in flight",
                ),
            )
            .await?
            == WriteStatus::Closed
        {
            return Ok(InFlightAction::OutputClosed);
        }
        Ok(InFlightAction::Continue)
    }

    fn session_workdir(&self, session_id: &str) -> PathBuf {
        self.sessions.get(session_id).map_or_else(
            || PathBuf::from("."),
            |state| state.session.agent().workdir().to_path_buf(),
        )
    }

    const fn in_flight_status(&self) -> InFlightAction {
        if self.output_closed {
            InFlightAction::OutputClosed
        } else {
            InFlightAction::Continue
        }
    }

    async fn parse_request(&mut self, line: &str) -> Result<Option<RpcRequest>> {
        match ox_jsonrpc::parse_request(line) {
            Ok(req) => Ok(Some(req)),
            Err(err_resp) => {
                _ = self.write_wire_message(&err_resp).await?;
                Ok(None)
            }
        }
    }

    async fn parse_request_value(&mut self, value: Value) -> Result<Option<RpcRequest>> {
        match ox_jsonrpc::parse_request_value(value) {
            Ok(req) => Ok(Some(req)),
            Err(err_resp) => {
                _ = self.write_wire_message(&err_resp).await?;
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
                .write_error(id.cloned(), RpcError::invalid_params("missing params"))
                .await?;
            return Ok(None);
        };

        match serde_json::from_value(value) {
            Ok(parsed) => Ok(Some(parsed)),
            Err(err) => {
                _ = self
                    .write_error(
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
    ) -> Result<WriteStatus> {
        if text.is_empty() {
            return Ok(WriteStatus::Written);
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

    async fn record_and_write_tool_call_start(
        &mut self,
        session_id: &str,
        tools: &ToolRegistry,
        workdir: &Path,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        input: ToolCallStartInput<'_>,
    ) -> Result<WriteStatus> {
        let kind = classify_tool_kind(input.name, tools.is_read_only(input.name));
        let title = format_tool_title(input.name, input.summary);
        let locations = extract_tool_locations(&input.arguments, workdir);
        tool_calls.insert(
            input.call_id.to_owned(),
            InFlightToolCall {
                title: title.clone(),
                arguments: input.arguments.clone(),
            },
        );
        self.write_tool_call_start(
            session_id,
            ToolCallStart {
                call_id: input.call_id,
                name: input.name,
                kind,
                title: &title,
                arguments: input.arguments,
                locations,
            },
        )
        .await
    }

    async fn write_tool_call_start(
        &mut self,
        session_id: &str,
        start: ToolCallStart<'_>,
    ) -> Result<WriteStatus> {
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": start.call_id,
            "kind": start.kind,
            "title": start.title,
            "name": start.name,
            "status": "in_progress",
            "rawInput": start.arguments,
        });
        if !start.locations.is_empty() {
            update["locations"] = Value::Array(start.locations);
        }
        self.write_session_update(session_id, update).await
    }

    async fn write_tool_call_result(
        &mut self,
        session_id: &str,
        call_id: &str,
        title: &str,
        content: &str,
        is_error: bool,
        rendered: ToolResultUpdate,
    ) -> Result<WriteStatus> {
        let status = if is_error { "failed" } else { "completed" };
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "title": title,
            "status": status,
            "rawOutput": content,
        });
        if !rendered.content.is_empty() {
            update["content"] = Value::Array(rendered.content);
        }
        if !rendered.locations.is_empty() {
            update["locations"] = Value::Array(rendered.locations);
        }
        self.write_session_update(session_id, update).await
    }

    async fn write_compacting(
        &mut self,
        session_id: &str,
        attempt: u32,
        max_attempts: u32,
    ) -> Result<WriteStatus> {
        if self.client_session_caps.compaction {
            self.write_session_update(
                session_id,
                json!({
                    "sessionUpdate": "compaction_update",
                    "status": "in_progress",
                    "attempt": attempt,
                    "maxAttempts": max_attempts,
                }),
            )
            .await
        } else {
            self.write_text_chunk(
                session_id,
                "agent_thought_chunk",
                &format!(
                    "[compaction] Compacting conversation (attempt {attempt}/{max_attempts})..."
                ),
            )
            .await
        }
    }

    async fn write_compacted(
        &mut self,
        session_id: &str,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger: CompactionTrigger,
    ) -> Result<WriteStatus> {
        if self.client_session_caps.compaction {
            self.write_session_update(
                session_id,
                json!({
                    "sessionUpdate": "compaction_update",
                    "status": "completed",
                    "beforeMessages": before_messages,
                    "afterMessages": after_messages,
                    "summaryChars": summary_chars,
                    "trigger": trigger.as_str(),
                }),
            )
            .await
        } else {
            self.write_text_chunk(
                session_id,
                "agent_thought_chunk",
                &format!("[compaction] Compacted {before_messages} messages to {after_messages}."),
            )
            .await
        }
    }

    async fn write_compaction_failed(
        &mut self,
        session_id: &str,
        error: &str,
        attempts: u32,
    ) -> Result<WriteStatus> {
        if self.client_session_caps.compaction {
            self.write_session_update(
                session_id,
                json!({
                    "sessionUpdate": "compaction_update",
                    "status": "failed",
                    "error": error,
                    "attempts": attempts,
                }),
            )
            .await
        } else {
            self.write_text_chunk(
                session_id,
                "agent_thought_chunk",
                &format!("[compaction] Compaction failed after {attempts} attempt(s): {error}"),
            )
            .await
        }
    }

    async fn write_compaction_warning(
        &mut self,
        session_id: &str,
        warning: &str,
    ) -> Result<WriteStatus> {
        if self.client_session_caps.notices {
            self.write_session_update(
                session_id,
                json!({
                    "sessionUpdate": "notice",
                    "level": "warning",
                    "message": warning,
                }),
            )
            .await
        } else {
            self.write_text_chunk(
                session_id,
                "agent_thought_chunk",
                &format!("[compaction] {warning}"),
            )
            .await
        }
    }

    async fn write_current_mode_update(
        &mut self,
        session_id: &str,
        mode: SessionMode,
    ) -> Result<WriteStatus> {
        self.write_session_update(
            session_id,
            json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": mode.as_str(),
            }),
        )
        .await
    }

    async fn write_config_option_update(
        &mut self,
        session_id: &str,
        config_options: &[SessionConfigOption],
    ) -> Result<WriteStatus> {
        self.write_session_update(
            session_id,
            json!({
                "sessionUpdate": "config_option_update",
                "configOptions": config_options,
            }),
        )
        .await
    }

    async fn write_session_update(
        &mut self,
        session_id: &str,
        update: Value,
    ) -> Result<WriteStatus> {
        let notification = RpcNotification::new(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": update,
            }),
        );
        self.write_wire_message(&notification).await
    }

    async fn write_result(&mut self, id: Value, result: Value) -> Result<WriteStatus> {
        let response = RpcResponse::ok(id, result);
        self.write_wire_message(&response).await
    }

    async fn write_error(&mut self, id: Option<Value>, error: RpcError) -> Result<WriteStatus> {
        let Some(id) = id else {
            return Ok(if self.output_closed {
                WriteStatus::Closed
            } else {
                WriteStatus::Written
            });
        };
        let response = RpcResponse::err(id, error);
        self.write_wire_message(&response).await
    }

    async fn write_wire_message<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<WriteStatus> {
        if self.output_closed {
            return Ok(WriteStatus::Closed);
        }
        match ox_jsonrpc::write_message(&mut self.writer, payload).await {
            Ok(()) => Ok(WriteStatus::Written),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                self.output_closed = true;
                Ok(WriteStatus::Closed)
            }
            Err(err) => Err(err.into()),
        }
    }
}

enum InFlightAction {
    Continue,
    Cancel,
    Close(Option<Value>),
    Shutdown(Option<Value>),
    OutputClosed,
}

enum LoopControl {
    Continue,
    Eof,
    Close(Option<Value>),
    Shutdown(Option<Value>),
    OutputClosed,
}

struct PreparedPromptTurn {
    session_id: String,
    user_message: Message,
    turn_messages: Vec<Message>,
    pre_turn_len: usize,
}

struct CompletedPromptTurn {
    stop_reason: &'static str,
    final_messages: Option<Vec<Message>>,
    turn_usage: Option<Usage>,
    compacted: bool,
    control: LoopControl,
}

enum PromptOutcome {
    Done(CompletedPromptTurn),
    Error {
        message: String,
        compacted: bool,
        saw_assistant_output: bool,
    },
}

async fn cancel_and_drain(
    cancel: &CancellationToken,
    pending_permissions: &mut HashMap<String, PendingAcpPermission>,
    stream: &mut AgentEventStream,
    perm_rx: &mut mpsc::UnboundedReceiver<PendingAcpPermission>,
    turn_usage: Option<Usage>,
    mut compacted: bool,
    control: LoopControl,
) -> PromptOutcome {
    deny_all_pending(pending_permissions);
    cancel.cancel();

    let mut final_messages = None;
    let drain_result = tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, async {
        loop {
            tokio::select! {
                biased;

                event = stream.next() => {
                    match event {
                        Some(AgentEvent::Done { messages, .. }) => {
                            final_messages = Some(messages);
                            break;
                        }
                        Some(AgentEvent::Compacted { .. }) => {
                            compacted = true;
                        }
                        Some(AgentEvent::Error(_)) | None => break,
                        Some(_) => {}
                    }
                }

                Some(pending) = perm_rx.recv() => {
                    pending.respond(PermissionDecision::Deny);
                }
            }
        }
    })
    .await;

    if drain_result.is_err() {
        tracing::debug!("timed out draining agent stream after cancellation");
    }

    PromptOutcome::Done(CompletedPromptTurn {
        stop_reason: "cancelled",
        final_messages,
        turn_usage,
        compacted,
        control,
    })
}

fn is_assistant_output(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta(text) | AgentEvent::ThinkingDelta(text) if !text.is_empty()
    ) || matches!(event, AgentEvent::ToolCallStart { .. })
}

fn derive_prompt_title(message: &Message) -> Option<String> {
    let mut normalized = String::new();
    for block in &message.content {
        if let ContentBlock::Text { text } = block {
            for word in text.split_whitespace() {
                if !normalized.is_empty() {
                    normalized.push(' ');
                }
                normalized.push_str(word);
            }
        }
    }
    if normalized.is_empty() {
        return None;
    }

    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{prefix}..."))
    } else {
        Some(prefix)
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn deny_all_pending(pending_permissions: &mut HashMap<String, PendingAcpPermission>) {
    for (_, pending) in pending_permissions.drain() {
        pending.respond(PermissionDecision::Deny);
    }
}

fn canonical_workdir(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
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
                RpcError::internal_error(format!(
                    "failed to load messages for session `{session_id}`: {err}"
                ))
            }),
        Ok(None) => Err(RpcError::invalid_params(format!(
            "unknown session `{session_id}`"
        ))),
        Err(err) => Err(RpcError::internal_error(format!(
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
            return Err(RpcError::internal_error(format!(
                "failed to fork session `{source_id}`: {err}"
            )));
        }
    };
    let messages = match guard.load_hydrated_active_messages(&forked.id) {
        Ok(messages) => messages,
        Err(err) => {
            _ = guard.delete_session(&forked.id);
            let forked_id = &forked.id;
            return Err(RpcError::internal_error(format!(
                "failed to load messages for forked session `{forked_id}`: {err}"
            )));
        }
    };
    Ok((forked, messages))
}

fn build_permission_options(tool_name: &str, cacheable: bool) -> Value {
    if tool_name == EXIT_PLAN_MODE_TOOL_NAME {
        json!([
            { "optionId": "allow_once", "name": "Exit plan mode", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Stay in plan mode", "kind": "reject_once" },
        ])
    } else if cacheable {
        json!([
            { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
            { "optionId": "allow_always", "name": "Allow in this session", "kind": "allow_always" },
            { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" },
            { "optionId": "reject_always", "name": "Deny in this session", "kind": "reject_always" },
        ])
    } else {
        json!([
            { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" },
        ])
    }
}

fn parse_permission_decision(
    response: &RpcResponse,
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
    let option_id = outcome_obj.get("optionId").and_then(Value::as_str);
    if outcome != Some("selected") {
        return (PermissionDecision::Deny, PermissionDecisionScope::Once);
    }
    match option_id {
        Some("allow_once") => (PermissionDecision::Allow, PermissionDecisionScope::Once),
        Some("allow_always") => (PermissionDecision::Allow, PermissionDecisionScope::Session),
        Some("reject_always") => (PermissionDecision::Deny, PermissionDecisionScope::Session),
        _ => (PermissionDecision::Deny, PermissionDecisionScope::Once),
    }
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

fn is_request_cancel_for(params: Option<&Value>, field: &str, prompt_id: Option<&Value>) -> bool {
    let Some(prompt_id) = prompt_id else {
        return false;
    };
    params.and_then(|v| v.get(field)) == Some(prompt_id)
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
struct SessionCancelParams {
    session_id: String,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use anyhow::anyhow;
    use futures_util::stream;
    use ox_core::agent::{
        AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, PermissionHandler as _,
        PermissionRequest,
    };
    use ox_core::client::{StopReason, Usage};
    use ox_core::hooks::PermissionDecision;
    use ox_core::message::Message;
    use ox_core::session::SessionStore;
    use ox_core::test_support::{AgentTestBuilder, TEST_MODEL};
    use ox_core::tools::ToolRegistry;
    use ox_jsonrpc::LineReader;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        ClientSessionCapabilities, CompletedPromptTurn, InFlightAction, LoopControl, PromptOutcome,
        Server, SessionState, WriteStatus,
    };
    use crate::permissions::permission_channel;
    use crate::{AcpSession, AcpSessionRequest};

    #[tokio::test]
    async fn finish_prompt_turn_and_persist_helpers_handle_store_errors() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        let mut server = test_server(Some(Arc::clone(&store)), false);
        insert_test_session(&mut server, dir.path(), "s-missing", Vec::new());

        let closed = server
            .finish_prompt_turn(
                Some(json!(1)),
                "s-missing",
                0,
                0,
                Message::user("hello"),
                CompletedPromptTurn {
                    stop_reason: "end_turn",
                    final_messages: Some(vec![Message::user("hello"), Message::assistant("hi")]),
                    turn_usage: None,
                    compacted: false,
                    control: LoopControl::Continue,
                },
            )
            .await
            .expect("finish_prompt_turn should write json-rpc error");
        assert!(!closed);

        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(1));
        assert_eq!(lines[0]["error"]["code"], json!(-32603));
        assert!(
            lines[0]["error"]["message"]
                .as_str()
                .expect("error message")
                .contains("failed to persist turn messages")
        );

        server.writer.clear();
        let closed = server
            .finish_prompt_turn(
                Some(json!(2)),
                "s-missing",
                0,
                0,
                Message::user("cancelled prompt"),
                CompletedPromptTurn {
                    stop_reason: "cancelled",
                    final_messages: Some(vec![Message::user("cancelled prompt")]),
                    turn_usage: None,
                    compacted: false,
                    control: LoopControl::Continue,
                },
            )
            .await
            .expect("cancelled turn tolerates store error");
        assert!(!closed);
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["result"]["stopReason"], json!("cancelled"));

        server.persist_submitted_user_message("s-missing", Message::user("fallback user"));
        assert_eq!(
            server.sessions["s-missing"].messages.last(),
            Some(&Message::user("fallback user"))
        );
    }

    #[tokio::test]
    async fn finish_prompt_turn_handles_shutdown_and_eof_after_persist_error() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        let mut server = test_server(Some(store), false);
        insert_test_session(&mut server, dir.path(), "s-missing", Vec::new());

        let closed = server
            .finish_prompt_turn(
                Some(json!(3)),
                "s-missing",
                0,
                0,
                Message::user("hello before shutdown"),
                CompletedPromptTurn {
                    stop_reason: "end_turn",
                    final_messages: Some(vec![
                        Message::user("hello before shutdown"),
                        Message::assistant("hi"),
                    ]),
                    turn_usage: None,
                    compacted: false,
                    control: LoopControl::Shutdown(Some(json!(99))),
                },
            )
            .await
            .expect("finish_prompt_turn should reply to shutdown after persist error");
        assert!(closed);
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], json!(3));
        assert_eq!(lines[0]["error"]["code"], json!(-32603));
        assert_eq!(lines[1]["id"], json!(99));
        assert_eq!(lines[1]["result"], json!({}));

        server.writer.clear();
        let closed = server
            .finish_prompt_turn(
                Some(json!(4)),
                "s-missing",
                0,
                0,
                Message::user("hello before eof"),
                CompletedPromptTurn {
                    stop_reason: "end_turn",
                    final_messages: Some(vec![
                        Message::user("hello before eof"),
                        Message::assistant("hi"),
                    ]),
                    turn_usage: None,
                    compacted: false,
                    control: LoopControl::Eof,
                },
            )
            .await
            .expect("finish_prompt_turn should exit on eof after persist error");
        assert!(closed);
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(4));
        assert_eq!(lines[0]["error"]["code"], json!(-32603));
    }

    #[tokio::test]
    async fn finish_loop_control_close_fires_session_end_only_when_agent_did_not() {
        let dir = TempDir::new().expect("tempdir");
        let marker = dir.path().join("close_hook.log");
        let marker_path = marker.display();
        let make_hooks = || {
            ox_core::hooks::HookRunner::new(vec![ox_core::hooks::HookConfig {
                event: ox_core::hooks::HookEvent::SessionEnd,
                matchers: Vec::new(),
                command: vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    format!(r"printf 'ended\n' >> '{marker_path}'"),
                ],
                timeout_ms: Some(5_000),
                on_error: ox_core::hooks::HookErrorPolicy::default(),
            }])
        };

        let mut server = test_server(None, false);
        let (perm_handler, perm_rx) = permission_channel();
        let permission_cache = perm_handler.session_cache();
        let agent = AgentTestBuilder::new(dir.path())
            .build()
            .with_hooks(make_hooks());
        let before = agent.session_end_hook_count();
        server.sessions.insert(
            "s-early-cancel".to_owned(),
            SessionState {
                session: AcpSession::new(agent),
                messages: Vec::new(),
                permission_rx: Some(perm_rx),
                permission_cache,
                cumulative_usage: Usage::default(),
                needs_title_update: true,
            },
        );

        let closed = server
            .finish_loop_control(
                "s-early-cancel",
                before,
                LoopControl::Close(Some(json!(10))),
            )
            .await
            .expect("close when agent exited before SessionEnd");
        assert!(!closed);
        assert!(!server.sessions.contains_key("s-early-cancel"));
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "ended\n",
            "LoopControl::Close must fire SessionEnd when Agent::run exited before running hooks"
        );

        let (perm_handler2, perm_rx2) = permission_channel();
        let permission_cache2 = perm_handler2.session_cache();
        let agent2 = AgentTestBuilder::new(dir.path())
            .build()
            .with_hooks(make_hooks());
        let before2 = agent2.session_end_hook_count();
        agent2.run_session_end_hooks().await;
        server.sessions.insert(
            "s-already-fired".to_owned(),
            SessionState {
                session: AcpSession::new(agent2),
                messages: Vec::new(),
                permission_rx: Some(perm_rx2),
                permission_cache: permission_cache2,
                cumulative_usage: Usage::default(),
                needs_title_update: true,
            },
        );

        let closed2 = server
            .finish_loop_control(
                "s-already-fired",
                before2,
                LoopControl::Close(Some(json!(11))),
            )
            .await
            .expect("close when agent already ran SessionEnd");
        assert!(!closed2);
        assert!(!server.sessions.contains_key("s-already-fired"));
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "ended\nended\n",
            "LoopControl::Close must not double-fire SessionEnd when Agent::run already ran it"
        );
    }

    #[test]
    fn reload_session_messages_replaces_cached_messages_from_store() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-1", "Test", TEST_MODEL, "/tmp")
                .expect("create session");
            guard
                .append_message("s-1", &Message::user("persisted-1"))
                .expect("append msg 1");
            guard
                .append_message("s-1", &Message::assistant("persisted-2"))
                .expect("append msg 2");
        }

        let mut server = test_server(Some(store), false);
        insert_test_session(&mut server, dir.path(), "s-1", vec![Message::user("stale")]);

        server.reload_session_messages("s-1", Message::user("fallback"));

        assert_eq!(
            server.sessions["s-1"].messages,
            vec![
                Message::user("persisted-1"),
                Message::assistant("persisted-2")
            ]
        );
    }

    #[test]
    fn reload_session_messages_preserves_user_message_for_ephemeral_and_store_errors() {
        let dir = TempDir::new().expect("tempdir");

        let mut ephemeral = test_server(None, false);
        insert_test_session(
            &mut ephemeral,
            dir.path(),
            "s-ephemeral",
            vec![Message::user("earlier")],
        );

        ephemeral.reload_session_messages("s-ephemeral", Message::user("prompt after compaction"));

        let session = ephemeral.sessions.get("s-ephemeral").expect("session");
        assert_eq!(
            session.messages,
            vec![
                Message::user("earlier"),
                Message::user("prompt after compaction")
            ]
        );
        assert!(!session.needs_title_update);

        let store = Arc::new(Mutex::new(
            SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-corrupt", "Corrupt", TEST_MODEL, "/tmp")
                .expect("create session");
            let dangling = Message {
                role: ox_core::message::Role::User,
                content: vec![ox_core::message::ContentBlock::Attachment {
                    media_type: "text/plain".to_owned(),
                    filename: None,
                    source: ox_core::message::AttachmentSource::BlobRef {
                        sha256: "missing-blob-hash".to_owned(),
                        size_bytes: 1,
                    },
                }],
            };
            guard
                .append_message("s-corrupt", &dangling)
                .expect("append dangling attachment message");
        }
        let mut backed = test_server(Some(store), false);
        insert_test_session(&mut backed, dir.path(), "s-corrupt", Vec::new());

        backed.reload_session_messages("s-corrupt", Message::user("preserved on error"));

        let corrupt = backed.sessions.get("s-corrupt").expect("session");
        assert_eq!(corrupt.messages, vec![Message::user("preserved on error")]);
    }

    #[tokio::test]
    async fn replay_attachment_percent_encodes_resource_uri() {
        let cases = [
            (
                Some("dir/my report 100% #1?v=2.pdf"),
                "file:///dir/my%20report%20100%25%20%231%3Fv%3D2.pdf",
            ),
            (Some(""), "file:///attachment"),
            (Some("///"), "file:///attachment"),
        ];

        for (filename, expected_uri) in cases {
            let mut server = test_server(None, false);

            let status = server
                .write_user_attachment_chunk(
                    "s-1",
                    "application/pdf",
                    filename,
                    &ox_core::message::AttachmentSource::Base64 {
                        data: "AAAA".to_owned(),
                    },
                )
                .await
                .expect("replay attachment");
            assert_eq!(status, WriteStatus::Written);

            let lines = parse_output_lines(&server.writer);
            assert_eq!(lines.len(), 1);
            assert_eq!(
                lines[0]["params"]["update"]["content"]["resource"]["uri"],
                json!(expected_uri)
            );
        }
    }

    #[tokio::test]
    async fn drive_prompt_stream_denies_pending_permissions_on_stream_termination() {
        let cases: [(&str, Option<AgentEvent>); 3] = [
            (
                "done event",
                Some(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                }),
            ),
            ("error event", Some(AgentEvent::Error("boom".into()))),
            ("unexpected stream end", None),
        ];

        for (label, terminal_event) in cases {
            let (_reader_tx, reader_rx) = tokio::io::duplex(64);
            let (writer_tx, writer_rx) = tokio::io::duplex(4096);
            let mut server = test_server_with_io(reader_rx, writer_tx, None, false);
            let (perm_handler, mut perm_rx) = permission_channel();
            let check_task = tokio::spawn(async move {
                perm_handler
                    .check(&PermissionRequest {
                        tool_call_id: Some("call-1"),
                        tool_name: "bash",
                        arguments: &json!({ "command": "ls" }),
                        summary: Some("ls"),
                        read_only: Some(false),
                        reason: Some("needs approval"),
                    })
                    .await
            });

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let stream_handle = tokio::spawn(async move {
                let mut out = LineReader::new(writer_rx);
                let line = out
                    .read_line()
                    .await
                    .expect("read wire line")
                    .expect("permission request line");
                let msg: Value = serde_json::from_str(&line).expect("valid json-rpc line");
                assert_eq!(
                    msg.get("method"),
                    Some(&json!("session/request_permission"))
                );
                if let Some(ev) = terminal_event {
                    _ = tx.send(ev);
                }
            });

            let agent_stream: AgentEventStream =
                Box::pin(stream::unfold(rx, |mut rx| async move {
                    let item = rx.recv().await?;
                    Some((item, rx))
                }));
            let outcome = server
                .drive_prompt_stream(
                    "s-1",
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream,
                    &mut perm_rx,
                    CancellationToken::new(),
                )
                .await
                .expect("drive_prompt_stream should finish");

            stream_handle.await.expect("join emitter");
            let decision = check_task.await.expect("permission check should resolve");
            assert_eq!(decision, PermissionDecision::Deny, "case `{label}`");
            match label {
                "error event" => assert!(matches!(outcome, PromptOutcome::Error { .. })),
                _ => assert!(matches!(outcome, PromptOutcome::Done(_))),
            }
        }
    }

    #[tokio::test]
    async fn handle_in_flight_line_returns_parse_error_for_malformed_json() {
        let mut server = test_server(None, false);
        let mut pending = HashMap::new();

        let action = server
            .handle_in_flight_line("{not valid json", "s-1", Some(&json!(1)), &mut pending)
            .await
            .expect("handle_in_flight_line should succeed");

        assert!(matches!(action, InFlightAction::Continue));
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], Value::Null);
        assert_eq!(lines[0]["error"]["code"], json!(-32700));
    }

    #[tokio::test]
    async fn handle_in_flight_line_returns_invalid_request_preserving_id() {
        let mut server = test_server(None, false);
        let mut pending = HashMap::new();

        let action = server
            .handle_in_flight_line(
                r#"{"jsonrpc":"2.0","id":42,"method":123}"#,
                "s-1",
                Some(&json!(1)),
                &mut pending,
            )
            .await
            .expect("handle_in_flight_line should succeed");

        assert!(matches!(action, InFlightAction::Continue));
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(42));
        assert_eq!(lines[0]["error"]["code"], json!(-32600));
    }

    #[tokio::test]
    async fn handle_in_flight_line_rejects_malformed_request_missing_method() {
        let mut server = test_server(None, false);
        let mut pending = HashMap::new();

        let action = server
            .handle_in_flight_line(
                r#"{"jsonrpc":"2.0","id":42}"#,
                "s-1",
                Some(&json!(1)),
                &mut pending,
            )
            .await
            .expect("handle in-flight line");

        assert!(matches!(action, InFlightAction::Continue));
        let lines = parse_output_lines(&server.writer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(42));
        assert_eq!(lines[0]["error"]["code"], json!(-32600));
    }

    #[tokio::test]
    async fn write_compaction_failed_respects_client_compaction_capability() {
        let mut cap_server = test_server(None, true);
        let status = cap_server
            .write_compaction_failed("s-1", "upstream timeout", 3)
            .await
            .expect("write compaction_update");
        assert_eq!(status, WriteStatus::Written);
        let cap_lines = parse_output_lines(&cap_server.writer);
        assert_eq!(cap_lines.len(), 1);
        assert_eq!(
            cap_lines[0]["params"]["update"],
            json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": "upstream timeout",
                "attempts": 3,
            })
        );

        let mut fallback_server = test_server(None, false);
        let status = fallback_server
            .write_compaction_failed("s-1", "upstream timeout", 3)
            .await
            .expect("write fallback thought chunk");
        assert_eq!(status, WriteStatus::Written);
        let fallback_lines = parse_output_lines(&fallback_server.writer);
        assert_eq!(fallback_lines.len(), 1);
        assert_eq!(
            fallback_lines[0]["params"]["update"]["sessionUpdate"],
            json!("agent_thought_chunk")
        );
        let text = fallback_lines[0]["params"]["update"]["content"]["text"]
            .as_str()
            .expect("thought text");
        assert!(text.contains("3 attempt(s)"));
        assert!(text.contains("upstream timeout"));
    }

    type DummyFactory = fn(AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>>;

    fn dummy_factory(_req: AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>> {
        std::future::ready(Err(anyhow!("unused in unit test")))
    }

    fn test_server(
        session_store: Option<Arc<Mutex<SessionStore>>>,
        compaction_cap: bool,
    ) -> Server<tokio::io::Empty, Vec<u8>, DummyFactory> {
        test_server_with_io(
            tokio::io::empty(),
            Vec::new(),
            session_store,
            compaction_cap,
        )
    }

    fn test_server_with_io<R: tokio::io::AsyncRead + Unpin, W>(
        reader: R,
        writer: W,
        session_store: Option<Arc<Mutex<SessionStore>>>,
        compaction_cap: bool,
    ) -> Server<R, W, DummyFactory> {
        Server {
            reader: LineReader::new(reader),
            writer,
            output_closed: false,
            attachment_max_bytes: 1024,
            session_store,
            factory: dummy_factory as DummyFactory,
            sessions: HashMap::new(),
            client_session_caps: ClientSessionCapabilities {
                compaction: compaction_cap,
                notices: false,
            },
            next_perm_request_id: 1,
        }
    }

    fn insert_test_session(
        server: &mut Server<tokio::io::Empty, Vec<u8>, DummyFactory>,
        workdir: &std::path::Path,
        session_id: &str,
        messages: Vec<Message>,
    ) {
        let (perm_handler, perm_rx) = permission_channel();
        let permission_cache = perm_handler.session_cache();
        let agent = AgentTestBuilder::new(workdir).build();
        server.sessions.insert(
            session_id.to_owned(),
            SessionState {
                session: AcpSession::new(agent),
                messages,
                permission_rx: Some(perm_rx),
                permission_cache,
                cumulative_usage: Usage::default(),
                needs_title_update: true,
            },
        );
    }

    fn parse_output_lines(buf: &[u8]) -> Vec<Value> {
        String::from_utf8_lossy(buf)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("valid json-rpc line"))
            .collect()
    }
}
