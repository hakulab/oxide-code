//! Session hydration, worker registration, persisted session helpers, and activation locks for
//! [`SessionHost`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::future::join_all;
use jiff::Timestamp;
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::elicitation::ElicitationHandler;
use ox_core::message::Message;
use ox_core::session::{
    ForkPoint, SessionError, SessionLease, SessionRecord, SessionStore, with_session_store,
};
use ox_jsonrpc::RpcError;
use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::{
    DEFAULT_ACP_SESSION_TITLE, HostedSession, HydrationGuard, SessionActivationGuard, SessionHost,
    canonical_workdir,
};
use crate::capability_router::{CapabilityRouter, DynamicToolsMask};
use crate::client_router::{AttachMode, AttachedClientRouter, SessionElicitationHandler};
use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
use crate::commands::build_session_commands;
use crate::config::{build_config_options, build_mode_state};
use crate::event_bus::{ClientId, SessionEventBus};
use crate::permissions::{PendingAcpPermission, permission_channel_with_router};
use crate::server::protocol::AcpClientCapabilities;
use crate::session_worker::{
    AutoCloseClaimFn, SessionCommand, SessionRuntimeMeta, SessionWorkerInit, spawn_session_worker,
};
use crate::writer::OutboundWriter;
use crate::{AcpMcpServer, AcpSession, AcpSessionRequest};

pub(super) struct InitialClientAttach<'a> {
    pub(super) client_id: ClientId,
    pub(super) writer: &'a OutboundWriter,
    pub(super) caps: AcpClientCapabilities,
    pub(super) client_rpc: &'a Arc<PendingClientRpcRegistry>,
}

pub(super) struct RegisteredSession {
    pub(super) event_bus: Arc<SessionEventBus>,
    pub(super) cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

pub(super) struct BuiltSessionRequest {
    pub(super) req: AcpSessionRequest,
    pub(super) permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    pub(super) client_router: Arc<AttachedClientRouter>,
    pub(super) capability_router: Arc<CapabilityRouter>,
}

pub(super) struct SessionRegistration {
    pub(super) session_id: String,
    pub(super) session: AcpSession,
    pub(super) messages: Vec<Message>,
    pub(super) permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    pub(super) client_router: Arc<AttachedClientRouter>,
    pub(super) capability_router: Arc<CapabilityRouter>,
    pub(super) needs_title_update: bool,
    pub(super) title: Option<String>,
    pub(super) session_lease: Option<SessionLease>,
    pub(super) initial_cost_micros: Option<i64>,
    pub(super) created_at_ms: i64,
    pub(super) untrusted: bool,
    pub(super) auto_close_when_idle_detached: bool,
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
        let built = self
            .build_session_request(
                session_id.to_owned(),
                Some(workdir),
                Vec::new(),
                false,
                false,
                None,
            )
            .await;

        let mut session = match self.factory.create_session(built.req).await {
            Ok(session) => session,
            Err(err) => {
                tracing::warn!(
                    session_id,
                    error = %format_args!("{err:#}"),
                    "failed to create session during plugin prompt hydration"
                );
                return None;
            }
        };
        attach_terminal_shutdown(&mut session, Arc::clone(&built.capability_router));

        if lock_unpoisoned(&self.state).shutting_down {
            session.run_shutdown().await;
            return None;
        }

        let sid = session_id.to_owned();
        let session_lease =
            match with_session_store(store, move |guard| guard.acquire_lease(&sid)).await {
                Ok(lease) => lease,
                Err(err) => {
                    session.run_shutdown().await;
                    tracing::warn!(
                        session_id,
                        error = %err,
                        "failed to acquire session lease during plugin prompt hydration"
                    );
                    return None;
                }
            };
        session
            .agent_mut()
            .set_session_async(Arc::clone(store), session_id)
            .await;

        let (modes_json, config_options_json) = match serialize_session_ui_state(&session) {
            Ok(values) => values,
            Err(err) => {
                session.run_shutdown().await;
                tracing::warn!(
                    session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize session state during plugin prompt hydration"
                );
                return None;
            }
        };
        let (command_catalog, _available_commands) = build_session_commands(&session).await;

        let needs_title_update = record.title == DEFAULT_ACP_SESSION_TITLE && messages.is_empty();
        let title = (!record.title.is_empty()).then_some(record.title);
        let registered = self
            .register_session(
                SessionRegistration {
                    session_id: session_id.to_owned(),
                    session,
                    messages,
                    permission_rx: built.permission_rx,
                    client_router: built.client_router,
                    capability_router: built.capability_router,
                    needs_title_update,
                    title,
                    session_lease,
                    initial_cost_micros: record.cost_micros,
                    created_at_ms: record.created_at,
                    untrusted: false,
                    auto_close_when_idle_detached: true,
                },
                command_catalog,
                modes_json,
                config_options_json,
                None,
                Some(&mut hydration_guard),
            )
            .await?;

        Some(registered.cmd_tx)
    }

    pub(super) async fn build_session_request(
        &self,
        session_id: String,
        cwd: Option<PathBuf>,
        mcp_servers: Vec<AcpMcpServer>,
        read_only: bool,
        untrusted: bool,
        initial_client: Option<InitialClientAttach<'_>>,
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

        let (permission_handler, permission_rx) =
            permission_channel_with_router(Arc::downgrade(&capability_router));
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
            // In multi-client daemon mode, always register dynamic capability tools with
            // fallback to workspace `ox-plugin-tools` so clients attaching later can take over.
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

    pub(super) async fn register_session(
        self: &Arc<Self>,
        reg: SessionRegistration,
        command_catalog: HeadlessCommandCatalog,
        modes_json: Value,
        config_options_json: Value,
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
            untrusted,
            auto_close_when_idle_detached,
        } = reg;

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

        let now_ms = Timestamp::now().as_millisecond();
        let runtime_meta = Arc::new(Mutex::new(SessionRuntimeMeta {
            workdir: session.agent().workdir().to_path_buf(),
            tools: Arc::clone(session.agent().tools()),
            title,
            model: session.agent().config().model.clone(),
            mode: session.agent().session_mode(),
            is_running: false,
            created_at_ms,
            updated_at_ms: now_ms,
            modes_json,
            config_options_json,
        }));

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

    pub(super) fn prune_unused_activation_locks(&self) {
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

pub(super) fn serialize_session_ui_state(session: &AcpSession) -> Result<(Value, Value)> {
    let modes_json = serde_json::to_value(build_mode_state(session.agent()))?;
    let config_options_json = serde_json::to_value(build_config_options(session))?;
    Ok((modes_json, config_options_json))
}

pub(super) fn attach_terminal_shutdown(
    session: &mut AcpSession,
    capability_router: Arc<CapabilityRouter>,
) {
    session.push_on_shutdown(move || async move {
        capability_router.release_all_terminals().await;
    });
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

pub(super) async fn ensure_persisted_session_exists(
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

pub(super) async fn load_persisted_session(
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

pub(super) async fn fork_persisted_session(
    store: &Arc<Mutex<SessionStore>>,
    source_id: &str,
) -> std::result::Result<(SessionRecord, Vec<Message>), RpcError> {
    let source_id = source_id.to_owned();
    with_session_store(store, move |guard| {
        let forked = match guard.fork_session(&source_id, ForkPoint::Head) {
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
    })
    .await
}

pub(super) async fn rollback_forked_session(store: &Arc<Mutex<SessionStore>>, session_id: &str) {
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

pub(super) async fn update_forked_working_dir(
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
