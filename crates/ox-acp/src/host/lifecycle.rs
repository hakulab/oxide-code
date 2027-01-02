//! Session hydration, worker registration, activation locks, and exit hooks for [`SessionHost`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::future::join_all;
use jiff::Timestamp;
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::elicitation::ElicitationHandler;
use ox_core::message::Message;
use ox_core::session::{
    SessionError, SessionLease, SessionRecord, SessionStore, with_session_store,
};
use ox_jsonrpc::RpcError;
use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::{DEFAULT_ACP_SESSION_TITLE, HostedSession, SessionHost, canonical_workdir};
use crate::capability_router::{CapabilityRouter, DynamicToolsMask};
use crate::client_router::{AttachMode, AttachedClientRouter, SessionElicitationHandler};
use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
use crate::commands::build_session_commands;
use crate::config::{build_config_options, build_mode_state};
use crate::event_bus::{ClientId, SessionEventBus};
use crate::permissions::{PendingAcpPermission, permission_channel};
use crate::server::protocol::AcpClientCapabilities;
use crate::server::replay::replay_session_history;
use crate::session_worker::{
    AutoCloseClaimFn, SessionCommand, SessionRuntimeMeta, SessionWorkerInit, spawn_session_worker,
};
use crate::writer::{OutboundWriter, WriteStatus};
use crate::{AcpMcpServer, AcpSession, AcpSessionRequest};

pub(super) struct SessionActivationGuard {
    host: Arc<SessionHost>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for SessionActivationGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.host.prune_unused_activation_locks();
    }
}

struct HydrationGuard<'a> {
    host: &'a SessionHost,
    active: bool,
}

impl<'a> HydrationGuard<'a> {
    fn enter(host: &'a SessionHost) -> Option<Self> {
        let mut guard = lock_unpoisoned(&host.state);
        if guard.shutting_down {
            return None;
        }
        guard.hydrating_sessions += 1;
        Some(Self { host, active: true })
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for HydrationGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let should_notify = {
            let mut guard = lock_unpoisoned(&self.host.state);
            guard.hydrating_sessions = guard.hydrating_sessions.saturating_sub(1);
            guard.sessions.is_empty()
                && guard.hydrating_sessions == 0
                && guard.closing_sessions == 0
        };
        if should_notify {
            self.host.session_closed_notify.notify_waiters();
        }
    }
}

pub(super) struct InitialClientAttach<'a> {
    pub(super) client_id: ClientId,
    pub(super) writer: &'a OutboundWriter,
    pub(super) caps: AcpClientCapabilities,
    pub(super) client_rpc: &'a Arc<PendingClientRpcRegistry>,
}

struct RegisteredSession {
    event_bus: Arc<SessionEventBus>,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

struct BuiltSessionRequest {
    req: AcpSessionRequest,
    permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    client_router: Arc<AttachedClientRouter>,
    capability_router: Arc<CapabilityRouter>,
}

struct SessionRegistration {
    session_id: String,
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    client_router: Arc<AttachedClientRouter>,
    capability_router: Arc<CapabilityRouter>,
    needs_title_update: bool,
    title: Option<String>,
    session_lease: Option<SessionLease>,
    initial_cost_micros: Option<i64>,
    created_at_ms: i64,
    auto_close_when_idle_detached: bool,
}

struct SessionUiSnapshot {
    modes_json: Value,
    config_options_json: Value,
    available_commands_update: Value,
}

pub(super) enum SessionStoreBootstrap {
    None,
    CreateNew {
        store: Arc<Mutex<SessionStore>>,
    },
    AttachExisting {
        store: Arc<Mutex<SessionStore>>,
        delete_on_err: bool,
        update_workdir_from: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionAutoClosePolicy {
    Persistent,
    AutoCloseWhenIdleDetached,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionHistoryReplay {
    Skip,
    Replay,
}

pub(super) struct SessionBootstrapParams {
    pub(super) session_id: String,
    pub(super) cwd: Option<PathBuf>,
    pub(super) mcp_servers: Vec<AcpMcpServer>,
    pub(super) read_only: bool,
    pub(super) untrusted: bool,
    pub(super) messages: Vec<Message>,
    pub(super) needs_title_update: bool,
    pub(super) title: Option<String>,
    pub(super) initial_cost_micros: Option<i64>,
    pub(super) created_at_ms: i64,
    pub(super) auto_close: SessionAutoClosePolicy,
    pub(super) store: SessionStoreBootstrap,
    pub(super) replay_history: SessionHistoryReplay,
}

pub(super) struct BootstrappedSession {
    pub(super) event_bus: Arc<SessionEventBus>,
    pub(super) cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub(super) modes_json: Value,
    pub(super) config_options_json: Value,
    pub(super) available_commands_update: Value,
}

pub(super) enum BootstrapError {
    Rpc(RpcError),
    ClientClosed,
    ShuttingDown,
}

enum HydrationLookup {
    Ready(Box<SessionRecord>, Vec<Message>),
    NotFound,
    Archived,
}

impl SessionHost {
    pub(super) async fn hydrate_persisted_session_for_enqueue(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Option<mpsc::UnboundedSender<SessionCommand>> {
        let store = self.config.session_store.clone()?;
        let _activation_guard = self.acquire_session_activation_lock(session_id).await;
        self.hydrate_persisted_session_for_enqueue_locked(&store, session_id)
            .await
    }

    pub(super) async fn bootstrap_session(
        self: &Arc<Self>,
        params: SessionBootstrapParams,
        initial_client: Option<InitialClientAttach<'_>>,
    ) -> std::result::Result<BootstrappedSession, BootstrapError> {
        self.bootstrap_session_inner(params, initial_client, None)
            .await
    }

    async fn bootstrap_session_inner(
        self: &Arc<Self>,
        params: SessionBootstrapParams,
        initial_client: Option<InitialClientAttach<'_>>,
        hydration_guard: Option<&mut HydrationGuard<'_>>,
    ) -> std::result::Result<BootstrappedSession, BootstrapError> {
        let rollback_store = match &params.store {
            SessionStoreBootstrap::AttachExisting {
                store,
                delete_on_err: true,
                ..
            } => Some(Arc::clone(store)),
            _ => None,
        };
        let session_id = params.session_id.clone();
        let outcome = self
            .bootstrap_session_body(params, initial_client, hydration_guard)
            .await;
        if outcome.is_err()
            && let Some(store) = rollback_store
        {
            rollback_session(&store, &session_id).await;
        }
        outcome
    }

    async fn bootstrap_session_body(
        self: &Arc<Self>,
        params: SessionBootstrapParams,
        initial_client: Option<InitialClientAttach<'_>>,
        hydration_guard: Option<&mut HydrationGuard<'_>>,
    ) -> std::result::Result<BootstrappedSession, BootstrapError> {
        let SessionBootstrapParams {
            session_id,
            cwd,
            mcp_servers,
            read_only,
            untrusted,
            messages,
            needs_title_update,
            title,
            initial_cost_micros,
            created_at_ms,
            auto_close,
            store,
            replay_history,
        } = params;

        let built = self
            .build_session_request(
                session_id.clone(),
                cwd,
                mcp_servers,
                read_only,
                untrusted,
                initial_client.as_ref(),
            )
            .await;

        let mut session = self
            .factory
            .create_session(built.req)
            .await
            .map_err(|err| {
                BootstrapError::Rpc(crate::internal_error(format!(
                    "failed to create agent: {err:#}"
                )))
            })?;
        attach_terminal_shutdown(&mut session, Arc::clone(&built.capability_router));
        if read_only {
            session.restrict_to_read_only();
        }
        if lock_unpoisoned(&self.state).shutting_down {
            session.run_shutdown().await;
            return Err(BootstrapError::ShuttingDown);
        }

        let session_lease = self
            .attach_session_store(&mut session, &session_id, store)
            .await?;
        if replay_history == SessionHistoryReplay::Replay
            && let Some(client) = &initial_client
        {
            replay_initial_history(&mut session, client.writer, &session_id, &messages).await?;
        }

        let (modes_json, config_options_json) = match serialize_session_ui_state(&session) {
            Ok(values) => values,
            Err(err) => {
                session.run_shutdown().await;
                return Err(BootstrapError::Rpc(crate::internal_error(format!(
                    "failed to serialize session state: {err:#}"
                ))));
            }
        };
        let (command_catalog, available_commands_update) = build_session_commands(&session).await;

        let reg = SessionRegistration {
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
            created_at_ms,
            auto_close_when_idle_detached: auto_close
                == SessionAutoClosePolicy::AutoCloseWhenIdleDetached,
        };
        let ui_snapshot = SessionUiSnapshot {
            modes_json: modes_json.clone(),
            config_options_json: config_options_json.clone(),
            available_commands_update: available_commands_update.clone(),
        };
        let registered = self
            .register_session(
                reg,
                command_catalog,
                ui_snapshot,
                initial_client,
                hydration_guard,
            )
            .await
            .ok_or(BootstrapError::ShuttingDown)?;

        Ok(BootstrappedSession {
            event_bus: registered.event_bus,
            cmd_tx: registered.cmd_tx,
            modes_json,
            config_options_json,
            available_commands_update,
        })
    }

    async fn attach_session_store(
        &self,
        session: &mut AcpSession,
        session_id: &str,
        store: SessionStoreBootstrap,
    ) -> std::result::Result<Option<SessionLease>, BootstrapError> {
        match store {
            SessionStoreBootstrap::None => {
                session.agent_mut().set_session_id(session_id);
                Ok(None)
            }
            SessionStoreBootstrap::CreateNew { store } => {
                let model = session.agent().config().model.clone();
                let workdir = canonical_workdir(session.agent().workdir());
                let sid = session_id.to_owned();
                let created = with_session_store(&store, move |guard| {
                    guard.create_session(&sid, DEFAULT_ACP_SESSION_TITLE, &model, &workdir)
                })
                .await;
                if let Err(err) = created {
                    session.run_shutdown().await;
                    return Err(BootstrapError::Rpc(crate::internal_error(format!(
                        "failed to persist session: {err}"
                    ))));
                }
                let lease = acquire_session_lease(session, &store, session_id, true).await?;
                session
                    .agent_mut()
                    .set_session_async(store, session_id)
                    .await;
                Ok(lease)
            }
            SessionStoreBootstrap::AttachExisting {
                store,
                delete_on_err,
                update_workdir_from,
            } => {
                if let Some(prev_workdir) = update_workdir_from {
                    update_session_working_dir(
                        &store,
                        session_id,
                        &prev_workdir,
                        session.agent().workdir(),
                    )
                    .await;
                }
                let lease =
                    acquire_session_lease(session, &store, session_id, delete_on_err).await?;
                session
                    .agent_mut()
                    .set_session_async(store, session_id)
                    .await;
                Ok(lease)
            }
        }
    }

    async fn hydrate_persisted_session_for_enqueue_locked(
        self: &Arc<Self>,
        store: &Arc<Mutex<SessionStore>>,
        session_id: &str,
    ) -> Option<mpsc::UnboundedSender<SessionCommand>> {
        self.await_closing_session(session_id).await;
        if let Some(cmd_tx) = lock_unpoisoned(&self.state)
            .sessions
            .get(session_id)
            .map(|hosted| hosted.handle.cmd_tx.clone())
        {
            return Some(cmd_tx);
        }

        let mut hydration_guard = HydrationGuard::enter(self)?;
        let (record, messages, workdir) = load_hydratable_session(store, session_id).await?;
        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        let title = (!record.title.is_empty()).then_some(record.title);
        let params = SessionBootstrapParams {
            session_id: session_id.to_owned(),
            cwd: Some(workdir),
            mcp_servers: Vec::new(),
            read_only: false,
            untrusted: false,
            messages,
            needs_title_update,
            title,
            initial_cost_micros: record.cost_micros,
            created_at_ms: record.created_at,
            auto_close: SessionAutoClosePolicy::AutoCloseWhenIdleDetached,
            store: SessionStoreBootstrap::AttachExisting {
                store: Arc::clone(store),
                delete_on_err: false,
                update_workdir_from: None,
            },
            replay_history: SessionHistoryReplay::Skip,
        };
        match self
            .bootstrap_session_inner(params, None, Some(&mut hydration_guard))
            .await
        {
            Ok(bootstrapped) => Some(bootstrapped.cmd_tx),
            Err(BootstrapError::Rpc(err)) => {
                tracing::warn!(
                    session_id,
                    error = %err.message,
                    "failed to hydrate persisted session for plugin prompt"
                );
                None
            }
            Err(BootstrapError::ClientClosed | BootstrapError::ShuttingDown) => None,
        }
    }

    async fn build_session_request(
        &self,
        session_id: String,
        cwd: Option<PathBuf>,
        mcp_servers: Vec<AcpMcpServer>,
        read_only: bool,
        untrusted: bool,
        initial_client: Option<&InitialClientAttach<'_>>,
    ) -> BuiltSessionRequest {
        if let Some(client) = &initial_client {
            client.client_rpc.reopen_session(&session_id);
        }

        let client_router = Arc::new(
            AttachedClientRouter::new(
                session_id.clone(),
                self.config.detached_permission_policy,
                Arc::clone(&self.perm_id_counter),
                Arc::clone(&self.elicit_id_counter),
            )
            .with_cancel_on_deny(!self.config.single_connection_mode)
            .with_drop_on_full(!self.config.single_connection_mode),
        );
        if let Some(client) = &initial_client {
            client_router
                .attach(
                    client.client_id,
                    AttachMode::Interactive,
                    client.writer.clone(),
                    client.caps,
                )
                .await;
        }

        let capability_router = Arc::new(CapabilityRouter::new(
            session_id.clone(),
            self.config.proxy_client_capabilities,
        ));
        if let Some(client) = &initial_client {
            let rpc = ClientRpcHandle::new(
                session_id.clone(),
                client.writer.clone(),
                Arc::clone(client.client_rpc),
            );
            capability_router.attach_client(client.client_id, client.caps, rpc);
        }

        // Standalone stdio ACP clients manage unspecified read-only tool permissions, while
        // multi-client daemon sessions pass them through to match standalone TUI behavior.
        let (permission_handler, permission_rx) = permission_channel(
            Arc::downgrade(&capability_router),
            self.config.single_connection_mode,
        );
        let subagent_permission_handler = permission_handler.for_subagent();

        let effective = initial_client
            .as_ref()
            .map(|client| {
                client
                    .caps
                    .effective_for_proxying(self.config.proxy_client_capabilities)
            })
            .unwrap_or_default();
        let mask = if !self.config.single_connection_mode && self.config.proxy_client_capabilities {
            // In multi-client daemon mode, always register dynamic capability tools with fallback
            // to workspace `ox-plugin-tools` so clients attaching later can take over.
            DynamicToolsMask::ALL
        } else if initial_client.is_some() {
            DynamicToolsMask::from_capabilities(effective)
        } else {
            DynamicToolsMask::default()
        };
        let (tool_overrides, _terminal_registry) = capability_router.build_dynamic_tools(mask);

        let elicitation_handler: Option<Arc<dyn ElicitationHandler>> = (effective.elicitation.form
            || effective.elicitation.url
            || !self.config.single_connection_mode)
            .then(|| {
                Arc::new(SessionElicitationHandler::new(
                    Arc::clone(&client_router),
                    effective.elicitation.form,
                    effective.elicitation.url,
                )) as Arc<dyn ElicitationHandler>
            });

        let req = AcpSessionRequest {
            session_id,
            cwd,
            permission_handler,
            subagent_permission_handler,
            tool_overrides,
            elicitation_handler,
            mcp_servers,
            capability_router: Arc::clone(&capability_router),
            read_only,
            untrusted,
        };
        BuiltSessionRequest {
            req,
            permission_rx,
            client_router,
            capability_router,
        }
    }

    async fn register_session(
        self: &Arc<Self>,
        reg: SessionRegistration,
        command_catalog: HeadlessCommandCatalog,
        ui_snapshot: SessionUiSnapshot,
        initial_client: Option<InitialClientAttach<'_>>,
        hydration_guard: Option<&mut HydrationGuard<'_>>,
    ) -> Option<RegisteredSession> {
        let SessionRegistration {
            session_id,
            mut session,
            messages,
            permission_rx,
            client_router,
            capability_router,
            needs_title_update,
            title,
            session_lease,
            initial_cost_micros,
            created_at_ms,
            auto_close_when_idle_detached,
        } = reg;

        let untrusted = session.agent().trusted() == Some(false);

        let event_bus = Arc::new(SessionEventBus::new(
            self.config.emit_seq_meta,
            self.config.single_connection_mode,
        ));
        if !messages.is_empty() {
            event_bus.set_committed_messages(messages.clone());
        }
        if let Some(client) = &initial_client {
            let drop_on_full = !self.config.single_connection_mode;
            event_bus.subscribe_live(client.client_id, client.writer.clone(), drop_on_full);
        }

        let runtime_meta = build_runtime_meta(
            &session,
            RuntimeMetaInit {
                title,
                initial_cost_micros,
                created_at_ms,
                ui_snapshot,
            },
        );

        let (team, team_event_rx) = session.take_team();
        let output_closed = self
            .config
            .single_connection_mode
            .then(|| initial_client.as_ref().map(|c| c.writer.closed_token()))
            .flatten();
        let client_rpc = self
            .config
            .single_connection_mode
            .then(|| initial_client.as_ref().map(|c| Arc::clone(c.client_rpc)))
            .flatten();
        let client_session_caps = initial_client
            .as_ref()
            .map(|c| c.caps.session)
            .unwrap_or_default();

        let try_claim_auto_close = auto_close_when_idle_detached
            .then(|| make_auto_close_claim_hook(self, session_id.clone(), Arc::clone(&event_bus)));
        let on_exit = make_session_exit_hook(self, session_id.clone(), Arc::clone(&event_bus));

        let handle = spawn_session_worker(SessionWorkerInit {
            session_id: session_id.clone(),
            session,
            messages,
            permission_rx,
            team,
            team_event_rx,
            needs_title_update,
            command_catalog,
            event_bus: Arc::clone(&event_bus),
            client_router: Arc::clone(&client_router),
            output_closed,
            runtime_meta: Arc::clone(&runtime_meta),
            client_rpc,
            session_store: self.config.session_store.clone(),
            session_lease,
            initial_cost_micros,
            client_session_caps,
            daemon_mode: !self.config.single_connection_mode,
            try_claim_auto_close,
            on_exit: Some(on_exit),
        });
        let cmd_tx = handle.cmd_tx.clone();
        let hosted = HostedSession {
            handle,
            event_bus: Arc::clone(&event_bus),
            client_router,
            capability_router,
            runtime_meta,
            untrusted,
            auto_close_when_idle_detached,
            attach_pin: Arc::new(()),
        };
        let initial_client_id = initial_client.as_ref().map(|c| c.client_id);
        self.install_registered_session(session_id, hosted, initial_client_id, hydration_guard)
            .await?;

        Some(RegisteredSession { event_bus, cmd_tx })
    }

    async fn install_registered_session(
        &self,
        session_id: String,
        hosted: HostedSession,
        initial_client_id: Option<ClientId>,
        hydration_guard: Option<&mut HydrationGuard<'_>>,
    ) -> Option<()> {
        let insert_outcome = {
            let mut guard = lock_unpoisoned(&self.state);
            if guard.shutting_down {
                Err(hosted.handle)
            } else {
                if let Some(client_id) = initial_client_id {
                    guard
                        .client_attachments
                        .entry(client_id)
                        .or_default()
                        .insert(session_id.clone(), AttachMode::Interactive);
                }
                let old = guard.sessions.insert(session_id.clone(), hosted);
                if let Some(hydration_guard) = hydration_guard {
                    guard.hydrating_sessions = guard.hydrating_sessions.saturating_sub(1);
                    hydration_guard.disarm();
                }
                Ok(old)
            }
        };

        let old = match insert_outcome {
            Ok(old) => old,
            Err(handle) => {
                _ = handle.cmd_tx.send(SessionCommand::Shutdown);
                _ = handle.join.await;
                return None;
            }
        };
        if let Some(old) = old {
            _ = old.handle.cmd_tx.send(SessionCommand::Shutdown);
            self.retire_task(session_id, old.handle.join);
        }
        Some(())
    }

    pub(super) async fn acquire_session_activation_lock(
        self: &Arc<Self>,
        session_id: &str,
    ) -> SessionActivationGuard {
        let guard = self.session_activation_lock(session_id).lock_owned().await;
        SessionActivationGuard {
            host: Arc::clone(self),
            guard: Some(guard),
        }
    }

    fn session_activation_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = lock_unpoisoned(&self.activation_locks);
        Arc::clone(
            locks
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn prune_unused_activation_locks(&self) {
        let mut locks = lock_unpoisoned(&self.activation_locks);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }

    pub(super) async fn shutdown_and_await_session(&self, session_id: &str) {
        let old = lock_unpoisoned(&self.state).sessions.remove(session_id);
        if let Some(old) = old {
            _ = old.handle.cmd_tx.send(SessionCommand::Shutdown);
            _ = old.handle.join.await;
        }
        self.await_closing_session(session_id).await;
    }

    pub(super) async fn await_closing_session(&self, session_id: &str) {
        let handles = lock_unpoisoned(&self.state)
            .closing_tasks
            .remove(session_id);
        if let Some(handles) = handles {
            _ = join_all(handles).await;
        }
    }
}

async fn rollback_session(store: &Arc<Mutex<SessionStore>>, session_id: &str) {
    let rollback_id = session_id.to_owned();
    if let Err(del_err) =
        with_session_store(store, move |guard| guard.delete_session(&rollback_id)).await
    {
        tracing::warn!(
            session_id = %session_id,
            error = %del_err,
            "failed to roll back ACP session after bootstrap error"
        );
    }
}

fn attach_terminal_shutdown(session: &mut AcpSession, capability_router: Arc<CapabilityRouter>) {
    session.push_on_shutdown(move || async move {
        capability_router.release_all_terminals().await;
    });
}

async fn replay_initial_history(
    session: &mut AcpSession,
    writer: &OutboundWriter,
    session_id: &str,
    messages: &[Message],
) -> std::result::Result<(), BootstrapError> {
    let tools = Arc::clone(session.agent().tools());
    let workdir = session.agent().workdir().to_path_buf();
    if replay_session_history(writer, session_id, &tools, &workdir, messages).await
        == WriteStatus::Closed
    {
        session.run_shutdown().await;
        return Err(BootstrapError::ClientClosed);
    }
    Ok(())
}

fn serialize_session_ui_state(session: &AcpSession) -> Result<(Value, Value)> {
    let modes_json = serde_json::to_value(build_mode_state(session.agent()))?;
    let config_options_json = serde_json::to_value(build_config_options(session))?;
    Ok((modes_json, config_options_json))
}

async fn acquire_session_lease(
    session: &mut AcpSession,
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    delete_on_err: bool,
) -> std::result::Result<Option<SessionLease>, BootstrapError> {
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
        Ok(lease) => Ok(lease),
        Err(err) => {
            session.run_shutdown().await;
            Err(BootstrapError::Rpc(crate::internal_error(format!(
                "failed to acquire session lease: {err}"
            ))))
        }
    }
}

async fn update_session_working_dir(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    previous_workdir: &str,
    workdir: &Path,
) {
    let normalized = canonical_workdir(workdir);
    if normalized != previous_workdir {
        let id = session_id.to_owned();
        if let Err(err) = with_session_store(store, move |guard| {
            guard.update_working_dir(&id, &normalized)
        })
        .await
        {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to update forked ACP session working directory"
            );
        }
    }
}

async fn load_hydratable_session(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> Option<(SessionRecord, Vec<Message>, PathBuf)> {
    let sid = session_id.to_owned();
    let lookup = with_session_store(store, move |guard| {
        let Some(record) = guard.get_session(&sid)? else {
            return Ok(HydrationLookup::NotFound);
        };
        if record.archived_at.is_some() || guard.archived_ancestor_id(&sid)?.is_some() {
            return Ok(HydrationLookup::Archived);
        }
        let messages = guard.load_hydrated_active_messages(&sid)?;
        Ok::<_, SessionError>(HydrationLookup::Ready(Box::new(record), messages))
    })
    .await;

    let (record, messages) = match lookup {
        Ok(HydrationLookup::Ready(record, messages)) => (*record, messages),
        Ok(HydrationLookup::NotFound) => return None,
        Ok(HydrationLookup::Archived) => {
            tracing::info!(
                session_id,
                "refusing to hydrate archived persisted session for plugin prompt"
            );
            return None;
        }
        Err(err) => {
            tracing::warn!(
                session_id,
                error = %err,
                "failed to load persisted session for plugin prompt hydration"
            );
            return None;
        }
    };

    let workdir = PathBuf::from(&record.working_dir);
    if !workdir.is_dir() {
        tracing::warn!(
            session_id,
            working_dir = %record.working_dir,
            "refusing to hydrate persisted session with missing working directory"
        );
        return None;
    }

    Some((record, messages, workdir))
}

struct RuntimeMetaInit {
    title: Option<String>,
    initial_cost_micros: Option<i64>,
    created_at_ms: i64,
    ui_snapshot: SessionUiSnapshot,
}

fn build_runtime_meta(
    session: &AcpSession,
    init: RuntimeMetaInit,
) -> Arc<Mutex<SessionRuntimeMeta>> {
    let agent = session.agent();
    Arc::new(Mutex::new(SessionRuntimeMeta {
        workdir: agent.workdir().to_path_buf(),
        tools: Arc::clone(agent.tools()),
        title: init.title,
        model: agent.config().model.clone(),
        mode: agent.session_mode(),
        is_running: false,
        created_at_ms: init.created_at_ms,
        updated_at_ms: Timestamp::now().as_millisecond(),
        latest_context_tokens: 0,
        context_window: agent.config().context_window,
        cumulative_cost_micros: init.initial_cost_micros,
        modes_json: init.ui_snapshot.modes_json,
        config_options_json: init.ui_snapshot.config_options_json,
        available_commands_update: init.ui_snapshot.available_commands_update,
    }))
}

fn make_auto_close_claim_hook(
    host: &Arc<SessionHost>,
    claim_session_id: String,
    claim_bus: Arc<SessionEventBus>,
) -> AutoCloseClaimFn {
    let host_weak = Arc::downgrade(host);
    Box::new(move || {
        let host = host_weak.upgrade()?;
        {
            let mut guard = lock_unpoisoned(&host.state);
            let can_auto_close = guard.sessions.get(&claim_session_id).is_some_and(|hosted| {
                Arc::ptr_eq(&hosted.event_bus, &claim_bus)
                    && hosted.auto_close_when_idle_detached
                    && Arc::strong_count(&hosted.attach_pin) == 1
                    && hosted.client_router.attached_client_count() == 0
            });
            if !can_auto_close {
                return None;
            }
            let hosted = guard.sessions.remove(&claim_session_id)?;
            for set in guard.client_attachments.values_mut() {
                set.remove(&claim_session_id);
            }
            guard.retire_task(claim_session_id.clone(), hosted.handle.join);
            guard.closing_sessions += 1;
        }
        let finish_host = Arc::downgrade(&host);
        Some(Box::new(move || {
            if let Some(host) = finish_host.upgrade() {
                {
                    let mut guard = lock_unpoisoned(&host.state);
                    guard.closing_sessions = guard.closing_sessions.saturating_sub(1);
                }
                host.session_closed_notify.notify_waiters();
            }
        }))
    })
}

fn make_session_exit_hook(
    host: &Arc<SessionHost>,
    exit_session_id: String,
    exit_bus: Arc<SessionEventBus>,
) -> Box<dyn FnOnce() + Send> {
    let host_weak = Arc::downgrade(host);
    Box::new(move || {
        if let Some(host) = host_weak.upgrade() {
            let removed = {
                let mut guard = lock_unpoisoned(&host.state);
                let is_same_worker = guard
                    .sessions
                    .get(&exit_session_id)
                    .is_some_and(|hosted| Arc::ptr_eq(&hosted.event_bus, &exit_bus));
                if is_same_worker {
                    guard.sessions.remove(&exit_session_id);
                    for set in guard.client_attachments.values_mut() {
                        set.remove(&exit_session_id);
                    }
                    true
                } else {
                    false
                }
            };
            if removed {
                host.session_closed_notify.notify_waiters();
            }
        }
    })
}
