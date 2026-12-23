//! ACP session lifecycle handlers and persisted session helpers.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::future::join_all;
use jiff::Timestamp;
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::elicitation::ElicitationHandler;
use ox_core::message::Message;
use ox_core::session::{
    ForkPoint, SessionError, SessionLease, SessionListCursor, SessionRecord, SessionStore,
    generate_session_id,
};
use ox_core::tools::Tool;
use ox_jsonrpc::RpcError;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::AsyncRead;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::Server;
use super::protocol::{
    SessionCancelParams, SessionInfo, SessionListParams, SessionListResult, SessionLoadParams,
    SessionNewParams, parse_mcp_servers,
};
use super::replay::replay_session_history;
use crate::client_rpc::ClientRpcHandle;
use crate::commands::{AvailableCommand, build_session_commands};
use crate::config::{build_config_options, build_mode_state};
use crate::elicitation::AcpElicitationHandler;
use crate::permissions::{PendingAcpPermission, permission_channel};
use crate::proxy_fs::{AcpEditTool, AcpReadTool, AcpWriteTool, ProxiedFileTracker};
use crate::proxy_terminal::{
    AcpBashOutputTool, AcpBashStopTool, AcpBashTool, ProxiedTerminalRegistry,
};
use crate::session_worker::{SessionCommand, SessionWorkerInit, spawn_session_worker};
use crate::writer::WriteStatus;
use crate::{AcpMcpServer, AcpSession, AcpSessionRequest};

const DEFAULT_ACP_SESSION_TITLE: &str = "ACP session";
const DEFAULT_SESSION_LIST_PAGE_SIZE: usize = 50;

struct SessionRegistration {
    session_id: String,
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: mpsc::UnboundedReceiver<crate::permissions::PendingAcpPermission>,
    needs_title_update: bool,
    session_lease: Option<SessionLease>,
}

impl<R, F, Fut> Server<R, F>
where
    R: AsyncRead + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    pub(super) async fn handle_session_new(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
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
        let mcp_servers = match parse_mcp_servers(parsed.mcp_servers) {
            Ok(servers) => servers,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

        let session_id = generate_session_id();
        let (req, permission_rx, terminal_registry) =
            self.build_session_request(session_id.clone(), parsed.cwd, mcp_servers);
        let mut session = match (self.factory)(req).await {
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
        attach_terminal_shutdown(&mut session, terminal_registry);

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
        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id,
                session,
                messages: Vec::new(),
                permission_rx,
                needs_title_update: true,
                session_lease,
            },
            true,
        )
        .await
    }

    pub(super) async fn handle_session_list(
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

    pub(super) async fn handle_session_load(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        self.open_persisted_session("session/load", id, params, true)
            .await
    }

    pub(super) async fn handle_session_resume(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        self.open_persisted_session("session/resume", id, params, false)
            .await
    }

    pub(super) async fn handle_session_fork(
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
        let mcp_servers = match parse_mcp_servers(parsed.mcp_servers) {
            Ok(servers) => servers,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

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
        let (req, permission_rx, terminal_registry) =
            self.build_session_request(forked.id.clone(), cwd, mcp_servers);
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
                        crate::internal_error(format!("failed to create agent: {err:#}")),
                    )
                    .await?;
                return Ok(());
            }
        };
        attach_terminal_shutdown(&mut session, terminal_registry);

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
        let needs_title_update = forked.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id: forked.id,
                session,
                messages,
                permission_rx,
                needs_title_update,
                session_lease,
            },
            true,
        )
        .await
    }

    pub(super) async fn handle_session_close(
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
        let mcp_servers = match parse_mcp_servers(parsed.mcp_servers) {
            Ok(servers) => servers,
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };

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
        let (req, permission_rx, terminal_registry) =
            self.build_session_request(parsed.session_id.clone(), cwd, mcp_servers);
        let mut session = match (self.factory)(req).await {
            Ok(session) => session,
            Err(err) => {
                let err = crate::internal_error(format!("failed to create agent: {err:#}"));
                _ = self.writer.send_error(id, err).await?;
                return Ok(());
            }
        };
        attach_terminal_shutdown(&mut session, terminal_registry);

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
            if replay_session_history(
                &self.writer,
                &parsed.session_id,
                &tools,
                &workdir,
                &messages,
            )
            .await?
                == WriteStatus::Closed
            {
                return Ok(());
            }
        }

        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        self.finalize_and_register_session(
            id,
            SessionRegistration {
                session_id: parsed.session_id,
                session,
                messages,
                permission_rx,
                needs_title_update,
                session_lease,
            },
            false,
        )
        .await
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

    async fn finalize_and_register_session(
        &mut self,
        id: Option<Value>,
        reg: SessionRegistration,
        include_session_id: bool,
    ) -> Result<()> {
        let session_id = reg.session_id.clone();
        let modes = build_mode_state(reg.session.agent());
        let config_options = build_config_options(&reg.session);
        let (command_catalog, available_commands) = build_session_commands(&reg.session).await;
        self.register_session(reg, command_catalog);

        if let Some(id) = id {
            let result = if include_session_id {
                json!({
                    "sessionId": session_id,
                    "modes": modes,
                    "configOptions": config_options,
                })
            } else {
                json!({
                    "modes": modes,
                    "configOptions": config_options,
                })
            };
            _ = self.writer.send_result(id, result).await?;
        }
        self.send_available_commands_update(&session_id, &available_commands)
            .await?;
        Ok(())
    }

    fn register_session(
        &mut self,
        reg: SessionRegistration,
        command_catalog: HeadlessCommandCatalog,
    ) {
        let SessionRegistration {
            session_id,
            mut session,
            messages,
            permission_rx,
            needs_title_update,
            session_lease,
        } = reg;
        if let Some(old) = self.sessions.remove(&session_id) {
            _ = old.cmd_tx.send(SessionCommand::Shutdown);
            self.retire_task(session_id.clone(), old.join);
        }
        let (team, team_event_rx) = session.take_team();
        let handle = spawn_session_worker(SessionWorkerInit {
            session_id: session_id.clone(),
            session,
            messages,
            permission_rx,
            team,
            team_event_rx,
            needs_title_update,
            command_catalog,
            writer: self.writer.clone(),
            permissions: Arc::clone(&self.permissions),
            client_rpc: Arc::clone(&self.client_rpc),
            session_store: self.session_store.clone(),
            session_lease,
            client_session_caps: self.client_caps.session,
        });
        self.sessions.insert(session_id, handle);
    }

    fn build_session_request(
        &self,
        session_id: String,
        cwd: Option<PathBuf>,
        mcp_servers: Vec<AcpMcpServer>,
    ) -> (
        AcpSessionRequest,
        mpsc::UnboundedReceiver<PendingAcpPermission>,
        Option<Arc<ProxiedTerminalRegistry>>,
    ) {
        let (permission_handler, permission_rx) = permission_channel();
        let subagent_permission_handler = permission_handler.for_subagent();
        let effective = self
            .client_caps
            .effective_for_proxying(self.proxy_client_capabilities);
        let rpc = ClientRpcHandle::new(
            session_id.clone(),
            self.writer.clone(),
            Arc::clone(&self.client_rpc),
        );

        let mut tool_overrides: Vec<Arc<dyn Tool>> = Vec::new();
        if effective.fs.read_text_file || effective.fs.write_text_file {
            let tracker = Arc::new(ProxiedFileTracker::new());
            if effective.fs.read_text_file {
                tool_overrides.push(Arc::new(AcpReadTool::new(
                    rpc.clone(),
                    Arc::clone(&tracker),
                )));
            }
            if effective.fs.write_text_file {
                tool_overrides.push(Arc::new(AcpWriteTool::new(
                    rpc.clone(),
                    Arc::clone(&tracker),
                    effective.fs.read_text_file,
                )));
            }
            if effective.fs.read_text_file && effective.fs.write_text_file {
                tool_overrides.push(Arc::new(AcpEditTool::new(rpc.clone(), tracker)));
            }
        }

        let terminal_registry = if effective.terminal {
            let registry = Arc::new(ProxiedTerminalRegistry::new(rpc.clone()));
            tool_overrides.push(Arc::new(AcpBashTool::new(
                rpc.clone(),
                Arc::clone(&registry),
            )));
            tool_overrides.push(Arc::new(AcpBashOutputTool::new(
                rpc.clone(),
                Arc::clone(&registry),
            )));
            tool_overrides.push(Arc::new(AcpBashStopTool::new(
                rpc.clone(),
                Arc::clone(&registry),
            )));
            Some(registry)
        } else {
            None
        };

        let elicitation_handler: Option<Arc<dyn ElicitationHandler>> =
            if effective.elicitation.form || effective.elicitation.url {
                Some(Arc::new(AcpElicitationHandler::new(
                    rpc,
                    effective.elicitation.form,
                    effective.elicitation.url,
                )))
            } else {
                None
            };

        let req = AcpSessionRequest {
            session_id,
            cwd,
            permission_handler,
            subagent_permission_handler,
            tool_overrides,
            elicitation_handler,
            mcp_servers,
        };
        (req, permission_rx, terminal_registry)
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
}

fn attach_terminal_shutdown(
    session: &mut AcpSession,
    terminal_registry: Option<Arc<ProxiedTerminalRegistry>>,
) {
    if let Some(registry) = terminal_registry {
        session.push_on_shutdown(move || async move {
            registry.release_all().await;
        });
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
