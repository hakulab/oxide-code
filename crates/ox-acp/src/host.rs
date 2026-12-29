//! Multi-client ACP session host supporting concurrent attachments, event replay, permission
//! arbitration, and dynamic client capability routing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::future::join_all;
use jiff::Timestamp;
use ox_core::agent::{CancellationToken, SteeringMode};
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::elicitation::ElicitationHandler;
use ox_core::message::Message;
use ox_core::plugin::{PluginLifecycleEvent, PluginNoticeEvent};
use ox_core::session::{
    ForkPoint, SessionArchiveFilter, SessionError, SessionLease, SessionListCursor, SessionRecord,
    SessionStore, generate_session_id, with_session_store,
};
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, LineReader, ParsedFrame, Response as RpcResponse, RpcError,
};
use ox_protocol::plugin::EnqueueDelivery;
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
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::capability_router::{CapabilityRouter, DynamicToolsMask};
use crate::client_router::{
    AttachMode, AttachedClientRouter, DetachedPermissionPolicy, ELICITATION_RPC_ID_PREFIX,
    PERMISSION_RPC_ID_PREFIX, SessionActivityState, SessionElicitationHandler,
};
use crate::client_rpc::{CLIENT_RPC_ID_PREFIX, ClientRpcHandle, PendingClientRpcRegistry};
use crate::commands::{AvailableCommand, build_session_commands};
use crate::config::{build_config_options, build_mode_state};
use crate::event_bus::{ClientId, ReplayMode, ReplayStrategy, SessionEventBus};
use crate::permissions::{PendingAcpPermission, permission_channel_with_router};
use crate::server::protocol::{
    AcpClientCapabilities, InitializeParams, SessionCancelParams, SessionInfo, SessionListParams,
    SessionListResult, SessionLoadParams, SessionNewParams, SessionPromptParams,
    SessionSetConfigOptionParams, SessionSetModeParams, SessionSteeringParams, parse_mcp_servers,
};
use crate::server::replay::replay_session_history;
use crate::session_worker::{
    AutoCloseClaimFn, InvokePluginCommandRequest, QueuedPrompt, SessionCommand, SessionHandle,
    SessionRuntimeMeta, SessionWorkerInit, spawn_session_worker,
};
use crate::writer::{
    OutboundWriter, WriteStatus, parse_optional_params, parse_required_params,
    run_writer_loop_until,
};
use crate::{ACP_CANCEL_REQUEST_METHOD, AcpMcpServer, AcpSession, AcpSessionRequest};

const ACP_PROTOCOL_VERSION: u32 = 1;
const DEFAULT_ACP_SESSION_TITLE: &str = "ACP session";
const DEFAULT_SESSION_LIST_PAGE_SIZE: usize = 50;

/// Async factory constructing an [`AcpSession`] for each `session/new`, `session/load`,
/// `session/resume`, or `session/fork` request.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    /// Creates a new [`AcpSession`] for `req`.
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession>;
}

/// Outcome returned by an [`ExtraMethodHandler`] for non-standard JSON-RPC methods (such as
/// `daemon/*`).
pub enum ExtraMethodOutcome {
    /// Method was handled by the extension handler.
    Handled,
    /// Method is not owned by this handler. Fall through to `method_not_found`.
    NotFound,
    /// Method requested closing this client connection cleanly (optional response ID).
    CloseConnection(Option<Value>),
}

/// Context passed to [`ExtraMethodHandler::handle_method`] for the active client connection.
pub struct ConnectionContext<'a> {
    /// Unique identifier for this connected client.
    pub client_id: ClientId,
    /// Outbound JSON-RPC writer for this client connection.
    pub writer: &'a OutboundWriter,
    /// Shared [`SessionHost`] hosting all live sessions.
    pub host: &'a Arc<SessionHost>,
    pub(crate) client_caps: AcpClientCapabilities,
    pub(crate) client_rpc: &'a Arc<PendingClientRpcRegistry>,
}

impl ConnectionContext<'_> {
    /// Attaches this client connection to a live session on the host with replay.
    pub async fn attach_session(
        &self,
        session_id: &str,
        mode: AttachMode,
        replay: ReplayMode,
    ) -> std::result::Result<AttachOutcome, RpcError> {
        self.host
            .attach_client(AttachClientArgs {
                client_id: self.client_id,
                session_id,
                mode,
                replay,
                writer: self.writer,
                caps: self.client_caps,
                client_rpc: self.client_rpc,
            })
            .await
    }

    /// Detaches this client connection from a live session without closing it.
    pub fn detach_session(&self, session_id: &str) -> std::result::Result<(), RpcError> {
        self.host.detach_client(self.client_id, session_id)
    }
}

/// Extension hook allowing frontends such as `ox-daemon` to serve custom JSON-RPC methods
/// (`daemon/*`) on the same connection loop as ACP methods.
#[async_trait]
pub trait ExtraMethodHandler: Send + Sync {
    /// Dispatches a JSON-RPC method not handled by the standard ACP method set.
    async fn handle_method(
        &self,
        ctx: &ConnectionContext<'_>,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome>;
}

/// Configuration for [`SessionHost`].
pub struct SessionHostConfig {
    /// Maximum decoded byte size allowed for inline or file-backed prompt attachments.
    pub attachment_max_bytes: usize,
    /// When `true`, route `fs/*` and `terminal/*` tools through attached client capabilities.
    pub proxy_client_capabilities: bool,
    /// Optional SQLite session store enabling persisted sessions and snapshot replay.
    pub session_store: Option<Arc<Mutex<SessionStore>>>,
    /// Policy when zero interactive clients are attached and a permission or elicitation arrives.
    pub detached_permission_policy: DetachedPermissionPolicy,
    /// When `true`, include `params._meta.seq` on every `session/update` notification.
    pub emit_seq_meta: bool,
    /// When `true` (standalone `serve_stdio`), shut down all sessions on connection EOF or
    /// shutdown and use blocking single-client delivery.
    pub single_connection_mode: bool,
    /// Optional receiver of plugin lifecycle events used to refresh command catalogs across live
    /// sessions after plugin restarts.
    pub plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
}

impl SessionHostConfig {
    /// Creates a multi-client daemon host configuration.
    #[must_use]
    pub fn daemon(attachment_max_bytes: usize) -> Self {
        Self {
            attachment_max_bytes,
            proxy_client_capabilities: true,
            session_store: None,
            detached_permission_policy: DetachedPermissionPolicy::default(),
            emit_seq_meta: true,
            single_connection_mode: false,
            plugin_lifecycle_rx: None,
        }
    }

    /// Creates a single-connection stdio host configuration matching standalone `ox acp`.
    #[must_use]
    pub const fn stdio(attachment_max_bytes: usize) -> Self {
        Self {
            attachment_max_bytes,
            proxy_client_capabilities: true,
            session_store: None,
            detached_permission_policy: DetachedPermissionPolicy::Deny,
            emit_seq_meta: false,
            single_connection_mode: true,
            plugin_lifecycle_rx: None,
        }
    }
}

/// Snapshot summary of a live hosted session returned by [`SessionHost::list_live_sessions`].
#[derive(Debug, Clone)]
pub struct LiveSessionSummary {
    /// Session identifier.
    pub session_id: String,
    /// Canonical working directory path.
    pub cwd: String,
    /// Optional session title.
    pub title: Option<String>,
    /// Active model identifier.
    pub model: String,
    /// Active session mode identifier.
    pub mode: String,
    /// Current activity state.
    pub state: SessionActivityState,
    /// Number of currently attached clients.
    pub attached_clients: usize,
    /// Latest `session/update` sequence number emitted on this session.
    pub latest_seq: u64,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in Unix milliseconds.
    pub updated_at_ms: i64,
}

/// Result returned by [`ConnectionContext::attach_session`] after replaying history or delta
/// frames and promoting the client to live delivery.
#[derive(Debug, Clone)]
pub struct AttachOutcome {
    /// Session identifier.
    pub session_id: String,
    /// Attachment mode.
    pub mode: AttachMode,
    /// Current session activity state.
    pub state: SessionActivityState,
    /// Latest sequence number at attach time.
    pub latest_seq: u64,
    /// Replay strategy name (`"delta"` or `"snapshot"`).
    pub replayed_from: &'static str,
    /// Current ACP `modes` JSON payload.
    pub modes: Value,
    /// Current ACP `configOptions` JSON payload.
    pub config_options: Value,
}

struct HostedSession {
    handle: SessionHandle,
    event_bus: Arc<SessionEventBus>,
    client_router: Arc<AttachedClientRouter>,
    capability_router: Arc<CapabilityRouter>,
    runtime_meta: Arc<Mutex<SessionRuntimeMeta>>,
    untrusted: bool,
    auto_close_when_idle_detached: bool,
}

impl HostedSession {
    fn detach_handles(&self) -> SessionDetachHandles {
        SessionDetachHandles {
            event_bus: Arc::clone(&self.event_bus),
            client_router: Arc::clone(&self.client_router),
            capability_router: Arc::clone(&self.capability_router),
        }
    }
}

struct SessionDetachHandles {
    event_bus: Arc<SessionEventBus>,
    client_router: Arc<AttachedClientRouter>,
    capability_router: Arc<CapabilityRouter>,
}

impl SessionDetachHandles {
    fn detach(self, client_id: ClientId) {
        self.event_bus.unsubscribe(client_id);
        self.capability_router.detach_client(client_id);
        self.client_router.detach(client_id);
    }
}

enum SessionCloseAction {
    Detach {
        handles: SessionDetachHandles,
        remaining_clients: usize,
    },
    Close(HostedSession),
    NotFound,
}

struct HostState {
    sessions: HashMap<String, HostedSession>,
    closing_tasks: HashMap<String, Vec<JoinHandle<()>>>,
    /// Maps each connected `ClientId` to the `session_id`s and modes it is currently attached to.
    client_attachments: HashMap<ClientId, HashMap<String, AttachMode>>,
    hydrating_sessions: usize,
    closing_sessions: usize,
    shutting_down: bool,
    lifecycle_monitor: Option<JoinHandle<()>>,
}

struct SessionActivationGuard {
    host: Arc<SessionHost>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    lock: Option<Arc<AsyncMutex<()>>>,
}

impl Drop for SessionActivationGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.lock.take());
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

pub(crate) struct AttachClientArgs<'a> {
    pub(crate) client_id: ClientId,
    pub(crate) session_id: &'a str,
    pub(crate) mode: AttachMode,
    pub(crate) replay: ReplayMode,
    pub(crate) writer: &'a OutboundWriter,
    pub(crate) caps: AcpClientCapabilities,
    pub(crate) client_rpc: &'a Arc<PendingClientRpcRegistry>,
}

/// Multi-client ACP session host managing live `SessionWorker` tasks,
/// per-session [`SessionEventBus`]es, `AttachedClientRouter`s, and [`CapabilityRouter`]s.
pub struct SessionHost {
    config: SessionHostConfig,
    factory: Arc<dyn SessionFactory>,
    state: Mutex<HostState>,
    activation_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    next_client_id: AtomicU64,
    perm_id_counter: Arc<AtomicU64>,
    elicit_id_counter: Arc<AtomicU64>,
    session_closed_notify: Arc<Notify>,
}

impl SessionHost {
    /// Creates a new [`SessionHost`] backed by `factory`.
    pub fn new(mut config: SessionHostConfig, factory: Arc<dyn SessionFactory>) -> Arc<Self> {
        let lifecycle_rx = config.plugin_lifecycle_rx.take();
        let host = Arc::new(Self {
            config,
            factory,
            state: Mutex::new(HostState {
                sessions: HashMap::new(),
                closing_tasks: HashMap::new(),
                client_attachments: HashMap::new(),
                hydrating_sessions: 0,
                closing_sessions: 0,
                shutting_down: false,
                lifecycle_monitor: None,
            }),
            activation_locks: Mutex::new(HashMap::new()),
            next_client_id: AtomicU64::new(1),
            perm_id_counter: Arc::new(AtomicU64::new(1)),
            elicit_id_counter: Arc::new(AtomicU64::new(1)),
            session_closed_notify: Arc::new(Notify::new()),
        });
        if let Some(mut rx) = lifecycle_rx {
            let weak = Arc::downgrade(&host);
            let monitor = tokio::spawn(async move {
                while let Some(event) = rx.recv().await {
                    let Some(host) = weak.upgrade() else {
                        break;
                    };
                    match event {
                        PluginLifecycleEvent::Restarted { plugin } => {
                            host.notify_plugin_restarted(&plugin);
                        }
                        PluginLifecycleEvent::Unavailable { plugin, reason } => {
                            host.notify_plugin_unavailable(&plugin, &reason);
                        }
                        _ => {}
                    }
                }
            });
            lock_unpoisoned(&host.state).lifecycle_monitor = Some(monitor);
        }
        host
    }

    /// Returns a [`Notify`] woken whenever a live session worker exits.
    pub fn session_closed_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.session_closed_notify)
    }

    /// Returns the number of currently live session workers (including sessions currently being
    /// hydrated on demand or completing auto-close teardown).
    pub fn live_session_count(&self) -> usize {
        let guard = lock_unpoisoned(&self.state);
        guard.sessions.len() + guard.hydrating_sessions + guard.closing_sessions
    }

    /// Returns the number of currently connected clients.
    pub fn connected_client_count(&self) -> usize {
        lock_unpoisoned(&self.state).client_attachments.len()
    }

    /// Lists summaries of all live sessions, optionally filtered by working directory.
    pub fn list_live_sessions(&self, cwd_filter: Option<&Path>) -> Vec<LiveSessionSummary> {
        let filter_str = cwd_filter.map(canonical_workdir);
        let guard = lock_unpoisoned(&self.state);
        let mut out = Vec::with_capacity(guard.sessions.len());
        for (session_id, hosted) in &guard.sessions {
            let meta = lock_unpoisoned(&hosted.runtime_meta);
            let cwd = canonical_workdir(&meta.workdir);
            if let Some(ref filter) = filter_str
                && &cwd != filter
            {
                continue;
            }
            let state = hosted
                .client_router
                .waiting_state()
                .unwrap_or(if meta.is_running {
                    SessionActivityState::Running
                } else {
                    SessionActivityState::Idle
                });
            out.push(LiveSessionSummary {
                session_id: session_id.clone(),
                cwd,
                title: meta.title.clone(),
                model: meta.model.clone(),
                mode: meta.mode.as_str().to_owned(),
                state,
                attached_clients: hosted.client_router.attached_client_count(),
                latest_seq: hosted.event_bus.latest_seq(),
                created_at_ms: meta.created_at_ms,
                updated_at_ms: meta.updated_at_ms,
            });
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));
        out
    }

    /// Triggers a command catalog refresh on all live sessions (used after plugin restarts).
    pub fn refresh_all_commands(&self) {
        let guard = lock_unpoisoned(&self.state);
        for hosted in guard.sessions.values() {
            _ = hosted.handle.cmd_tx.send(SessionCommand::RefreshCommands);
        }
    }

    /// Enqueues a prompt onto a live or persisted hosted session from a plugin callback.
    ///
    /// Starts a new turn (broadcasting `session/update` notifications to attached clients) when
    /// the session is idle and `wake_if_idle` is `true`, and queues mid-turn steering when a turn
    /// is already active.
    ///
    /// On a live-session miss in multi-client daemon mode (`!single_connection_mode`) when
    /// `wake_if_idle` is `true` and a `session_store` is configured, hydrates the stopped
    /// persisted session on demand if it and its ancestors are not archived and its persisted
    /// working directory still exists. Hydrated workers automatically close once idle with zero
    /// attached clients unless a client attaches before exit, which promotes the session to a
    /// persistent live worker.
    ///
    /// Returns [`EnqueueDelivery::SessionNotFound`] when `session_id` is unknown, archived, has a
    /// missing working directory, cannot be hydrated, or when `wake_if_idle` is `false` on an
    /// idle or stopped session.
    pub async fn enqueue_prompt(
        self: &Arc<Self>,
        session_id: &str,
        prompt: String,
        source: Option<String>,
        wake_if_idle: bool,
    ) -> EnqueueDelivery {
        let existing_tx = {
            let guard = lock_unpoisoned(&self.state);
            guard
                .sessions
                .get(session_id)
                .map(|hosted| hosted.handle.cmd_tx.clone())
        };

        tracing::debug!(
            session_id,
            source = source.as_deref().unwrap_or("plugin"),
            wake_if_idle,
            hydrated = existing_tx.is_none(),
            "enqueuing plugin prompt"
        );

        if let Some(cmd_tx) = existing_tx
            && let Some(delivery) = send_enqueue_prompt(&cmd_tx, prompt.clone(), wake_if_idle).await
        {
            return delivery;
        }

        if !wake_if_idle
            || self.config.single_connection_mode
            || self.config.session_store.is_none()
        {
            return EnqueueDelivery::SessionNotFound;
        }

        let Some(cmd_tx) = self.hydrate_persisted_session_for_enqueue(session_id).await else {
            return EnqueueDelivery::SessionNotFound;
        };
        send_enqueue_prompt(&cmd_tx, prompt, true)
            .await
            .unwrap_or(EnqueueDelivery::SessionNotFound)
    }

    async fn hydrate_persisted_session_for_enqueue(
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

    async fn build_session_request(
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

    async fn register_session(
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

    /// Broadcasts a plugin `host/notice` update or clear to target live sessions (or all active
    /// sessions when `session_ids` is `None`).
    pub fn publish_plugin_notice(&self, session_ids: Option<&[String]>, event: &PluginNoticeEvent) {
        let guard = lock_unpoisoned(&self.state);
        match session_ids {
            Some(ids) => {
                for id in ids {
                    if let Some(hosted) = guard.sessions.get(id) {
                        _ = hosted
                            .handle
                            .cmd_tx
                            .send(SessionCommand::PublishPluginNotice(event.clone()));
                    }
                }
            }
            None => {
                for hosted in guard.sessions.values() {
                    _ = hosted
                        .handle
                        .cmd_tx
                        .send(SessionCommand::PublishPluginNotice(event.clone()));
                }
            }
        }
    }

    fn notify_plugin_restarted(&self, plugin_name: &str) {
        let guard = lock_unpoisoned(&self.state);
        for hosted in guard.sessions.values() {
            _ = hosted
                .handle
                .cmd_tx
                .send(SessionCommand::RefreshPluginManifest {
                    plugin_name: plugin_name.to_owned(),
                    refreshed_prompt_sections: None,
                });
        }
    }

    fn notify_plugin_unavailable(&self, plugin_name: &str, reason: &str) {
        let guard = lock_unpoisoned(&self.state);
        for hosted in guard.sessions.values() {
            _ = hosted
                .handle
                .cmd_tx
                .send(SessionCommand::PluginUnavailable {
                    plugin_name: plugin_name.to_owned(),
                    reason: reason.to_owned(),
                });
        }
    }

    async fn acquire_session_activation_lock(
        self: &Arc<Self>,
        session_id: &str,
    ) -> SessionActivationGuard {
        let lock = self.session_activation_lock(session_id);
        let guard = Arc::clone(&lock).lock_owned().await;
        SessionActivationGuard {
            host: Arc::clone(self),
            guard: Some(guard),
            lock: Some(lock),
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

    /// Gracefully shuts down all live sessions and awaits their completion.
    pub async fn shutdown_all(&self) {
        self.shutdown_all_with_force(false).await;
    }

    /// Shuts down all live sessions. When `force` is `true`, active worker tasks are aborted
    /// immediately after signalling shutdown. Otherwise workers drain gracefully.
    pub async fn shutdown_all_with_force(&self, force: bool) {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        {
            let mut guard = lock_unpoisoned(&self.state);
            guard.shutting_down = true;
            if let Some(monitor) = guard.lifecycle_monitor.take() {
                monitor.abort();
            }
            for (_, hosted) in guard.sessions.drain() {
                _ = hosted.handle.cmd_tx.send(SessionCommand::Shutdown);
                if force {
                    hosted.handle.join.abort();
                }
                handles.push(hosted.handle.join);
            }
            for (_, mut closing) in guard.closing_tasks.drain() {
                if force {
                    for task in &closing {
                        task.abort();
                    }
                }
                handles.append(&mut closing);
            }
        }
        _ = join_all(handles).await;
    }

    /// Attaches `client_id` to an existing live session with subscribe-before-snapshot replay.
    pub(crate) async fn attach_client(
        &self,
        args: AttachClientArgs<'_>,
    ) -> std::result::Result<AttachOutcome, RpcError> {
        let AttachClientArgs {
            client_id,
            session_id,
            mode,
            replay,
            writer,
            caps,
            client_rpc,
        } = args;
        let (event_bus, client_router, capability_router, runtime_meta) = {
            let mut guard = lock_unpoisoned(&self.state);
            let Some(hosted) = guard.sessions.get_mut(session_id) else {
                return Err(RpcError::invalid_params(format!(
                    "unknown live session `{session_id}`"
                )));
            };
            // Promote hydrated sessions atomically on attach lookup before replay awaits so a
            // finishing worker cannot self-close while this client is attaching.
            hosted.auto_close_when_idle_detached = false;
            (
                Arc::clone(&hosted.event_bus),
                Arc::clone(&hosted.client_router),
                Arc::clone(&hosted.capability_router),
                Arc::clone(&hosted.runtime_meta),
            )
        };

        // Subscribe atomically before reading snapshot or delta frames.
        let plan = event_bus.subscribe_and_plan_replay(client_id, replay);
        let latest_seq = plan.latest_seq;
        let replayed_from = self
            .replay_attach_plan(
                client_id,
                session_id,
                plan.strategy,
                writer,
                &event_bus,
                &runtime_meta,
            )
            .await?;

        let drop_on_full = !self.config.single_connection_mode;
        if !event_bus
            .finish_replay_and_promote(
                client_id,
                writer.clone(),
                plan.live_rx,
                latest_seq,
                drop_on_full,
            )
            .await
        {
            return Err(RpcError::internal_error(
                "client lagged or closed during attach promotion",
            ));
        }

        self.record_attached_session(client_id, session_id, mode, &event_bus)?;

        if mode == AttachMode::Interactive {
            let rpc = ClientRpcHandle::new(
                session_id.to_owned(),
                writer.clone(),
                Arc::clone(client_rpc),
            );
            capability_router.attach_client(client_id, caps, rpc);
        } else {
            capability_router.detach_client(client_id);
        }
        client_router
            .attach(client_id, mode, writer.clone(), caps)
            .await;

        let (state, modes, config_options) = {
            let meta = lock_unpoisoned(&runtime_meta);
            let state = client_router.waiting_state().unwrap_or(if meta.is_running {
                SessionActivityState::Running
            } else {
                SessionActivityState::Idle
            });
            (
                state,
                meta.modes_json.clone(),
                meta.config_options_json.clone(),
            )
        };

        Ok(AttachOutcome {
            session_id: session_id.to_owned(),
            mode,
            state,
            latest_seq,
            replayed_from,
            modes,
            config_options,
        })
    }

    async fn replay_attach_plan(
        &self,
        client_id: ClientId,
        session_id: &str,
        strategy: ReplayStrategy,
        writer: &OutboundWriter,
        event_bus: &SessionEventBus,
        runtime_meta: &Mutex<SessionRuntimeMeta>,
    ) -> std::result::Result<&'static str, RpcError> {
        match strategy {
            ReplayStrategy::Delta { frames } => {
                for (_, frame) in frames {
                    if writer.send_raw_line((*frame).clone()).await == WriteStatus::Closed {
                        event_bus.unsubscribe(client_id);
                        return Err(RpcError::internal_error(
                            "client stream closed during replay",
                        ));
                    }
                }
                Ok("delta")
            }
            ReplayStrategy::Snapshot {
                committed_messages,
                in_flight_frames,
            } => {
                if !committed_messages.is_empty() {
                    let (tools, workdir) = {
                        let meta = lock_unpoisoned(runtime_meta);
                        (Arc::clone(&meta.tools), meta.workdir.clone())
                    };
                    match replay_session_history(
                        writer,
                        session_id,
                        &tools,
                        &workdir,
                        &committed_messages,
                    )
                    .await
                    {
                        Ok(WriteStatus::Written) => {}
                        Ok(WriteStatus::Closed) => {
                            event_bus.unsubscribe(client_id);
                            return Err(RpcError::internal_error(
                                "client stream closed during snapshot replay",
                            ));
                        }
                        Err(err) => {
                            event_bus.unsubscribe(client_id);
                            return Err(RpcError::internal_error(format!(
                                "failed to replay session snapshot: {err}"
                            )));
                        }
                    }
                }
                for (_, frame) in in_flight_frames {
                    if writer.send_raw_line((*frame).clone()).await == WriteStatus::Closed {
                        event_bus.unsubscribe(client_id);
                        return Err(RpcError::internal_error(
                            "client stream closed during in-flight replay",
                        ));
                    }
                }
                Ok("snapshot")
            }
        }
    }

    fn record_attached_session(
        &self,
        client_id: ClientId,
        session_id: &str,
        mode: AttachMode,
        event_bus: &Arc<SessionEventBus>,
    ) -> std::result::Result<(), RpcError> {
        let mut guard = lock_unpoisoned(&self.state);
        let still_live = guard
            .sessions
            .get(session_id)
            .is_some_and(|hosted| Arc::ptr_eq(&hosted.event_bus, event_bus));
        if !still_live {
            event_bus.unsubscribe(client_id);
            return Err(RpcError::invalid_params(format!(
                "session `{session_id}` closed during attach"
            )));
        }
        guard
            .client_attachments
            .entry(client_id)
            .or_default()
            .insert(session_id.to_owned(), mode);
        Ok(())
    }

    /// Detaches `client_id` from `session_id` without closing the session.
    pub fn detach_client(
        &self,
        client_id: ClientId,
        session_id: &str,
    ) -> std::result::Result<(), RpcError> {
        let handles = {
            let mut guard = lock_unpoisoned(&self.state);
            if let Some(set) = guard.client_attachments.get_mut(&client_id) {
                set.remove(session_id);
            }
            let Some(hosted) = guard.sessions.get(session_id) else {
                return Err(RpcError::invalid_params(format!(
                    "unknown live session `{session_id}`"
                )));
            };
            hosted.detach_handles()
        };

        handles.detach(client_id);
        Ok(())
    }

    /// Detaches `client_id` from all sessions it was attached to (called on client disconnect).
    pub fn detach_client_all(&self, client_id: ClientId) {
        let targets: Vec<SessionDetachHandles> = {
            let mut guard = lock_unpoisoned(&self.state);
            let session_ids = guard
                .client_attachments
                .remove(&client_id)
                .unwrap_or_default();
            session_ids
                .into_keys()
                .filter_map(|sid| guard.sessions.get(&sid).map(HostedSession::detach_handles))
                .collect()
        };

        for handles in targets {
            handles.detach(client_id);
        }
    }

    /// Runs a single client JSON-RPC 2.0 connection over `reader` and `writer` until `shutdown` or
    /// EOF.
    pub async fn serve_connection<R, W>(
        self: &Arc<Self>,
        reader: R,
        writer: W,
        extra_handler: Option<Arc<dyn ExtraMethodHandler>>,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let client_id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.state)
            .client_attachments
            .insert(client_id, HashMap::new());

        let (outbound, out_rx, output_closed) = OutboundWriter::channel();
        let close_after_drain = CancellationToken::new();
        let conn = ClientConnection {
            client_id,
            host: Arc::clone(self),
            reader: LineReader::new(reader),
            writer: outbound,
            output_closed: output_closed.clone(),
            client_rpc: Arc::new(PendingClientRpcRegistry::new()),
            client_caps: AcpClientCapabilities::default(),
            extra_handler,
        };

        let conn_fut = async {
            let res = conn.run().await;
            close_after_drain.cancel();
            res
        };
        let writer_fut =
            run_writer_loop_until(writer, out_rx, output_closed, close_after_drain.clone());
        let (conn_res, writer_res) = tokio::join!(conn_fut, writer_fut);
        conn_res?;
        writer_res
    }

    fn retire_task(&self, session_id: String, join: JoinHandle<()>) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.closing_tasks.retain(|_, handles| {
            handles.retain(|handle| !handle.is_finished());
            !handles.is_empty()
        });
        guard
            .closing_tasks
            .entry(session_id)
            .or_default()
            .push(join);
    }

    async fn shutdown_and_await_session(&self, session_id: &str) {
        let old = lock_unpoisoned(&self.state).sessions.remove(session_id);
        if let Some(old) = old {
            _ = old.handle.cmd_tx.send(SessionCommand::Shutdown);
            _ = old.handle.join.await;
        }
        self.await_closing_session(session_id).await;
    }

    async fn await_closing_session(&self, session_id: &str) {
        let handles = lock_unpoisoned(&self.state)
            .closing_tasks
            .remove(session_id);
        if let Some(handles) = handles {
            _ = join_all(handles).await;
        }
    }
}

enum DispatchOutcome {
    Continue,
    CloseConnection(Option<Value>),
}

struct ClientConnection<R> {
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
    async fn run(mut self) -> Result<()> {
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
                untrusted: parsed.untrusted,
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

        let (forked, messages) = match fork_persisted_session(&store, &parsed.session_id).await {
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
                untrusted: parsed.untrusted,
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
            .into_steering_message(self.host.config.attachment_max_bytes)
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
            reply_to: self.writer.clone(),
            message,
            mode,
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
        // tearing down the running worker unless an untrusted client requests a live trusted one.
        if !self.host.config.single_connection_mode
            && let Some(live_untrusted) = self.lookup_live_session_for_open(&session_id, untrusted)
        {
            drop(activation_guard);
            if untrusted && !live_untrusted {
                let err = RpcError::invalid_request(format!(
                    "session `{session_id}` is already running as trusted and cannot be opened untrusted"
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
            match replay_session_history(&self.writer, &session_id, &tools, &workdir, &messages)
                .await
            {
                Ok(WriteStatus::Written) => {}
                Ok(WriteStatus::Closed) => {
                    session.run_shutdown().await;
                    return Ok(());
                }
                Err(err) => {
                    session.run_shutdown().await;
                    return Err(err);
                }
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
                untrusted,
                auto_close_when_idle_detached: false,
            },
            false,
        )
        .await
    }

    fn lookup_live_session_for_open(&self, session_id: &str, untrusted: bool) -> Option<bool> {
        let mut guard = lock_unpoisoned(&self.host.state);
        guard.sessions.get_mut(session_id).map(|hosted| {
            let live_untrusted = hosted.untrusted;
            if !untrusted || live_untrusted {
                hosted.auto_close_when_idle_detached = false;
            }
            live_untrusted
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
            }
            Err(err) => {
                _ = self.writer.send_error(id, err).await?;
            }
        }
        Ok(())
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
        let (command_catalog, available_commands) = build_session_commands(&reg.session).await;

        let Some(registered) = self
            .host
            .register_session(
                reg,
                command_catalog,
                modes_json.clone(),
                config_options_json.clone(),
                Some(InitialClientAttach {
                    client_id: self.client_id,
                    writer: &self.writer,
                    caps: self.client_caps,
                    client_rpc: &self.client_rpc,
                }),
                None,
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
        self.send_available_commands_update(&event_bus, &session_id, &available_commands)
            .await;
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

    async fn send_available_commands_update(
        &self,
        event_bus: &SessionEventBus,
        session_id: &str,
        available_commands: &[AvailableCommand],
    ) {
        _ = event_bus
            .publish_update(
                session_id,
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": available_commands,
                }),
            )
            .await;
    }

    async fn parse_params<T: DeserializeOwned>(
        &mut self,
        id: Option<&Value>,
        params: Option<Value>,
    ) -> Result<Option<T>> {
        parse_required_params(&self.writer, id, params).await
    }
}

struct InitialClientAttach<'a> {
    client_id: ClientId,
    writer: &'a OutboundWriter,
    caps: AcpClientCapabilities,
    client_rpc: &'a Arc<PendingClientRpcRegistry>,
}

struct RegisteredSession {
    event_bus: Arc<SessionEventBus>,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

struct PersistedSessionOpen {
    session_id: String,
    cwd: Option<PathBuf>,
    mcp_servers: Vec<AcpMcpServer>,
    id: Option<Value>,
    replay_history: bool,
    untrusted: bool,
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
    untrusted: bool,
    auto_close_when_idle_detached: bool,
}

fn serialize_session_ui_state(session: &AcpSession) -> Result<(Value, Value)> {
    let modes_json = serde_json::to_value(build_mode_state(session.agent()))?;
    let config_options_json = serde_json::to_value(build_config_options(session))?;
    Ok((modes_json, config_options_json))
}

async fn send_enqueue_prompt(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    prompt: String,
    wake_if_idle: bool,
) -> Option<EnqueueDelivery> {
    let (delivery_tx, delivery_rx) = oneshot::channel();
    let (reply_to, _rx, _closed) = OutboundWriter::channel_with_capacity(1);
    let queued = QueuedPrompt {
        client_id: 0,
        id: None,
        reply_to,
        user_message: Message::user(prompt),
    };
    cmd_tx
        .send(SessionCommand::EnqueuePrompt {
            queued,
            cancel: CancellationToken::new(),
            steer_if_busy: true,
            wake_if_idle,
            delivery_tx: Some(delivery_tx),
        })
        .ok()?;
    delivery_rx.await.ok()
}

enum HydrationLookup {
    Ready(Box<SessionRecord>, Vec<Message>),
    NotFound,
    Archived,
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

fn attach_terminal_shutdown(session: &mut AcpSession, capability_router: Arc<CapabilityRouter>) {
    session.push_on_shutdown(move || async move {
        capability_router.release_all_terminals().await;
    });
}

fn validate_cwd_param(cwd: Option<&Path>) -> std::result::Result<(), RpcError> {
    if let Some(dir) = cwd {
        if !dir.is_absolute() {
            return Err(RpcError::invalid_params(format!(
                "working directory must be an absolute path: {}",
                dir.display()
            )));
        }
        if !dir.is_dir() {
            return Err(RpcError::invalid_params(format!(
                "working directory does not exist or is not a directory: {}",
                dir.display()
            )));
        }
    }
    Ok(())
}

fn canonical_workdir(path: &Path) -> String {
    SessionStore::normalize_working_dir(&path.display().to_string())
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

async fn fork_persisted_session(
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
                return Err(crate::internal_error(format!(
                    "failed to load messages for forked session `{}`: {err}",
                    forked.id
                )));
            }
        };
        Ok((forked, messages))
    })
    .await
}

fn make_auto_close_claim_hook(
    host: &Arc<SessionHost>,
    claim_session_id: String,
    claim_bus: Arc<SessionEventBus>,
) -> AutoCloseClaimFn {
    let host_weak = Arc::downgrade(host);
    Box::new(move || {
        let host = host_weak.upgrade()?;
        let claimed = {
            let mut guard = lock_unpoisoned(&host.state);
            guard.closing_tasks.retain(|_, handles| {
                handles.retain(|handle| !handle.is_finished());
                !handles.is_empty()
            });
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
            guard
                .closing_tasks
                .entry(claim_session_id.clone())
                .or_default()
                .push(hosted.handle.join);
            guard.closing_sessions += 1;
            true
        };
        if !claimed {
            return None;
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::Result;
    use async_trait::async_trait;
    use futures_util::StreamExt as _;
    use indoc::indoc;
    use ox_core::agent::AgentConfig;
    use ox_core::catalog::ModelPricing;
    use ox_core::client::{
        ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire,
    };
    use ox_core::hooks::HookRunner;
    use ox_core::mailbox::AgentMailbox;
    use ox_core::permissions::SessionMode;
    use ox_core::plugin::{
        NoopHostCallback, PluginClient, PluginCommand, PluginConfig, PluginLifecycleEvent,
        PluginManager, PluginManifest, PluginNoticeEvent,
    };
    use ox_core::session::{SessionLeaseDir, SessionStore};
    use ox_core::subagent::{AgentSpawner, TeamEvent, TeamHandle};
    use ox_core::test_support::{
        AgentTestBuilder, ScriptedPlugin, ScriptedWire, TEST_MODEL, events_turn, text_turn,
    };
    use ox_core::tools::ToolRegistry;
    use ox_jsonrpc::{INVALID_PARAMS, INVALID_REQUEST, RpcError};
    use ox_protocol::plugin::{EnqueueDelivery, PluginCommandOutputMode};
    use ox_protocol::session::{
        SESSION_CLOSE_METHOD, SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
        SESSION_STEERING_METHOD, SessionCloseResult, SessionInjectContextResult,
        SessionInvokePluginCommandResult,
    };
    use ox_sys::sync::lock_unpoisoned;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::{Notify, mpsc};

    use super::{
        AttachClientArgs, AttachMode, ConnectionContext, ExtraMethodHandler, ExtraMethodOutcome,
        ReplayMode, SessionFactory, SessionHost, SessionHostConfig,
    };
    use crate::client_rpc::PendingClientRpcRegistry;
    use crate::server::protocol::AcpClientCapabilities;
    use crate::session_worker::ClientSessionCapabilities;
    use crate::writer::OutboundWriter;
    use crate::{AcpSession, AcpSessionRequest};

    struct SimpleFactory {
        workdir: PathBuf,
    }

    #[async_trait]
    impl SessionFactory for SimpleFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }
    }

    #[tokio::test]
    async fn session_new_rejects_nonexistent_cwd_and_pipelined_close_resume_cleans_up() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        let mut cfg = SessionHostConfig::stdio(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);

        let init = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            }),
        )
        .await;
        assert!(init.get("result").is_some());

        let missing_cwd = dir.path().join("does-not-exist");
        let bad = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": { "cwd": missing_cwd.display().to_string() }
            }),
        )
        .await;
        assert!(bad.get("error").is_some(), "expected error for missing cwd");

        let relative_cwd = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "session/new",
                "params": { "cwd": "." }
            }),
        )
        .await;
        assert!(
            relative_cwd["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("absolute")),
            "expected absolute-path error for relative cwd: {relative_cwd}"
        );

        let cwd_str = dir.path().display().to_string();
        store
            .lock()
            .expect("lock")
            .create_session("persisted-1", "test", TEST_MODEL, &cwd_str)
            .expect("create");
        let r1 = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/resume",
                "params": { "sessionId": "persisted-1", "cwd": cwd_str }
            }),
        )
        .await;
        assert!(r1.get("result").is_some(), "first resume failed: {r1}");

        let closed = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/close",
                "params": { "sessionId": "persisted-1" }
            }),
        )
        .await;
        assert!(closed.get("result").is_some(), "close failed: {closed}");

        let r2 = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/resume",
                "params": { "sessionId": "persisted-1", "cwd": cwd_str }
            }),
        )
        .await;
        assert!(r2.get("result").is_some(), "second resume failed: {r2}");

        drop(writer);
        host_task.await.expect("join").expect("serve ok");
        assert_eq!(host.live_session_count(), 0);
    }

    #[tokio::test]
    async fn observer_clients_are_rejected_on_all_mutating_session_rpcs() {
        let dir = TempDir::new().expect("tempdir");
        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut owner_w, mut owner_r, owner_task) = spawn_test_connection(&host, None);
        let (mut obs_w, mut obs_r, obs_task) =
            spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

        let created = send_test_rpc(
            &mut owner_w,
            &mut owner_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        let attached = send_test_rpc(
            &mut obs_w,
            &mut obs_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test/attach_observer",
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        assert!(attached.get("result").is_some());

        let mutating_cases = [
            (
                2,
                "session/prompt",
                json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hi" }] }),
            ),
            (
                3,
                "session/set_mode",
                json!({ "sessionId": session_id, "modeId": "plan" }),
            ),
            (
                4,
                "session/set_config_option",
                json!({ "sessionId": session_id, "configId": "model", "value": "other" }),
            ),
            (
                5,
                SESSION_STEERING_METHOD,
                json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "steer" }] }),
            ),
            (6, "session/cancel", json!({ "sessionId": session_id })),
            (7, SESSION_CLOSE_METHOD, json!({ "sessionId": session_id })),
            (
                8,
                SESSION_CLOSE_METHOD,
                json!({ "sessionId": session_id, "ifLastClient": true }),
            ),
            (
                9,
                SESSION_INJECT_CONTEXT_METHOD,
                json!({ "sessionId": session_id, "content": "blocked" }),
            ),
        ];

        for (req_id, method, params) in mutating_cases {
            let resp = send_test_rpc(
                &mut obs_w,
                &mut obs_r,
                json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params }),
            )
            .await;
            assert_eq!(
                resp["error"]["code"],
                json!(INVALID_REQUEST),
                "observer must be rejected on {method}: {resp}"
            );
        }

        assert_eq!(host.live_session_count(), 1);

        drop(obs_w);
        drop(owner_w);
        obs_task.await.expect("obs join").expect("obs ok");
        owner_task.await.expect("owner join").expect("owner ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn client_connection_drop_detaches_client_from_host() {
        let dir = TempDir::new().expect("tempdir");
        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut client_w, mut client_r, conn_task) = spawn_test_connection(&host, None);
        let created = send_test_rpc(
            &mut client_w,
            &mut client_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        assert!(created.get("result").is_some());

        assert_eq!(host.connected_client_count(), 1);
        assert_eq!(host.list_live_sessions(None)[0].attached_clients, 1);

        conn_task.abort();
        _ = conn_task.await;

        assert_eq!(host.connected_client_count(), 0);
        assert_eq!(host.list_live_sessions(None)[0].attached_clients, 0);
        host.shutdown_all().await;
    }

    struct BarrierFactory {
        workdir: PathBuf,
        calls: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl SessionFactory for BarrierFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("shared-worker")]));
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }
    }

    #[tokio::test]
    async fn concurrent_session_resume_and_load_single_flight_share_live_worker() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session(
                "offline-1",
                "test",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("seed persisted session");

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(BarrierFactory {
                workdir: dir.path().to_path_buf(),
                calls: Arc::clone(&calls),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
        );

        let (mut w1, mut r1, t1) = spawn_test_connection(&host, None);
        let (mut w2, mut r2, t2) = spawn_test_connection(&host, None);
        let cwd_str = dir.path().display().to_string();

        let c1_req = tokio::spawn({
            let cwd_str = cwd_str.clone();
            async move {
                let resp = send_test_rpc(
                    &mut w1,
                    &mut r1,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "session/resume",
                        "params": { "sessionId": "offline-1", "cwd": cwd_str }
                    }),
                )
                .await;
                (w1, r1, resp)
            }
        });
        entered.notified().await;

        let c2_req = tokio::spawn(async move {
            let resp = send_test_rpc(
                &mut w2,
                &mut r2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "session/load",
                    "params": { "sessionId": "offline-1", "cwd": cwd_str }
                }),
            )
            .await;
            (w2, r2, resp)
        });

        // Wait until Client 2 is genuinely queued on the per-session activation lock
        // (map entry + Client 1 + Client 2 => strong_count >= 3).
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let queued = lock_unpoisoned(&host.activation_locks)
                    .get("offline-1")
                    .is_some_and(|lock| Arc::strong_count(lock) >= 3);
                if queued {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("client 2 should queue behind activation lock");
        release.notify_one();

        let (w1, _r1, resp1) = c1_req.await.expect("join c1");
        let (w2, _r2, resp2) = c2_req.await.expect("join c2");
        assert!(resp1.get("result").is_some(), "c1 resume failed: {resp1}");
        assert!(resp2.get("result").is_some(), "c2 load failed: {resp2}");
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "single-flight activation must construct the session worker exactly once"
        );
        assert_eq!(host.live_session_count(), 1);
        assert_eq!(host.list_live_sessions(None)[0].attached_clients, 2);
        assert!(
            lock_unpoisoned(&host.activation_locks).is_empty(),
            "unused activation locks must be pruned after callers finish"
        );

        drop(w1);
        drop(w2);
        _ = t1.await;
        _ = t2.await;
        host.shutdown_all().await;
    }

    struct CostFactory {
        workdir: PathBuf,
        team_tx: Arc<Mutex<Option<mpsc::UnboundedSender<TeamEvent>>>>,
    }

    #[async_trait]
    impl SessionFactory for CostFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
            let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([events_turn([
                ResponseEvent::Usage(Usage {
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
                ResponseEvent::TextDelta("priced".to_owned()),
                ResponseEvent::Done(StopReason::EndTurn),
            ])]));
            let mut cfg = AgentConfig::new(TEST_MODEL);
            cfg.pricing = Some(ModelPricing {
                input: 0.01,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            });
            let agent = AgentTestBuilder::new(cwd)
                .wire(Arc::clone(&wire))
                .config(cfg)
                .build()
                .with_permission_handler(req.permission_handler);
            let (team_tx, team_rx) = mpsc::unbounded_channel();
            *self.team_tx.lock().expect("lock team_tx") = Some(team_tx.clone());
            let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
            let team = Arc::new(
                TeamHandle::with_mailbox(spawner, Arc::new(AgentMailbox::new()))
                    .with_event_sender(team_tx),
            );
            Ok(AcpSession::new(agent).with_team(team, team_rx))
        }
    }

    #[tokio::test]
    async fn session_cost_seeded_from_store_and_accumulates_team_turn_cost() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session(
                    "cost-session",
                    "cost",
                    TEST_MODEL,
                    &dir.path().display().to_string(),
                )
                .expect("create session");
            guard
                .add_session_cost_micros("cost-session", 25_000)
                .expect("seed cost");
        }

        let team_tx_slot = Arc::new(Mutex::new(None));
        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(CostFactory {
                workdir: dir.path().to_path_buf(),
                team_tx: Arc::clone(&team_tx_slot),
            }),
        );

        let (mut w, mut r, conn_task) = spawn_test_connection(&host, None);
        let resumed = send_test_rpc(
            &mut w,
            &mut r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/resume",
                "params": { "sessionId": "cost-session", "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        assert!(resumed.get("result").is_some());

        // Emit a subagent TeamEvent::TurnCost (+15_000 micros -> 40_000 micros = $0.04).
        let team_tx = team_tx_slot.lock().expect("lock").clone().expect("team tx");
        team_tx
            .send(TeamEvent::TurnCost {
                name: "sub-1".to_owned(),
                cost_micros: 15_000,
            })
            .expect("send team cost");

        let team_cost = loop {
            let v = read_test_frame(&mut r).await;
            if v["params"]["update"]["sessionUpdate"] == "usage_update" {
                break v["params"]["update"]["cost"]["amount"]
                    .as_f64()
                    .expect("amount");
            }
        };
        assert!((team_cost - 0.04).abs() < 1e-9, "got {team_cost}");

        // Now run a root prompt (+10_000 micros -> 50_000 micros = $0.05).
        write_test_rpc(
            &mut w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "cost-session", "prompt": [{ "type": "text", "text": "hi" }] }
            }),
        )
        .await;

        let mut last_cost = None;
        loop {
            let v = read_test_frame(&mut r).await;
            if v["params"]["update"]["sessionUpdate"] == "usage_update" {
                last_cost = v["params"]["update"]["cost"]["amount"].as_f64();
            }
            if v.get("id") == Some(&json!(2)) {
                break;
            }
        }
        let final_cost = last_cost.expect("root usage_update cost");
        assert!((final_cost - 0.05).abs() < 1e-9, "got {final_cost}");

        drop(w);
        _ = conn_task.await;
        host.shutdown_all().await;
    }

    struct LifecycleFactory {
        workdir_with_guard: PathBuf,
        guard_plugin: Arc<PluginClient>,
        refreshed_with_guard: Arc<AtomicUsize>,
        refreshed_without_guard: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl SessionFactory for LifecycleFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            let cwd = req.cwd.unwrap_or_else(|| self.workdir_with_guard.clone());
            let attach_guard = cwd == self.workdir_with_guard;
            let mut cfg = AgentConfig::new(TEST_MODEL);
            if attach_guard {
                cfg.session_mode = SessionMode::Auto;
            }
            let mut agent = AgentTestBuilder::new(cwd)
                .wire(Arc::new(ScriptedWire::from_turns([])))
                .config(cfg)
                .build()
                .with_permission_handler(req.permission_handler);
            let counter = if attach_guard {
                let plugin = Arc::clone(&self.guard_plugin);
                agent = agent.with_hooks(
                    HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&plugin)]),
                );
                agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![plugin]))));
                Arc::clone(&self.refreshed_with_guard)
            } else {
                Arc::clone(&self.refreshed_without_guard)
            };
            Ok(AcpSession::new(agent).with_on_plugin_manifest_refresh(
                move |_agent, plugin_name, _| {
                    if plugin_name == "guard" {
                        counter.fetch_add(1, Ordering::AcqRel);
                    }
                },
            ))
        }
    }

    #[tokio::test]
    async fn plugin_lifecycle_unavailable_downgrades_auto_mode_and_restarted_refreshes_manifest() {
        let dir = TempDir::new().expect("tempdir");
        let work_a = dir.path().join("with-guard");
        let work_b = dir.path().join("without-guard");
        std::fs::create_dir_all(&work_a).expect("create work_a");
        std::fs::create_dir_all(&work_b).expect("create work_b");

        let (lifecycle_tx, lifecycle_rx) = mpsc::unbounded_channel();
        let fail_marker = dir.path().join("fail-guard");
        let guard_plugin = spawn_mock_guard_plugin(dir.path(), &fail_marker, lifecycle_tx).await;

        let refreshed_a = Arc::new(AtomicUsize::new(0));
        let refreshed_b = Arc::new(AtomicUsize::new(0));
        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.plugin_lifecycle_rx = Some(lifecycle_rx);
        let host = SessionHost::new(
            cfg,
            Arc::new(LifecycleFactory {
                workdir_with_guard: work_a.clone(),
                guard_plugin: Arc::clone(&guard_plugin),
                refreshed_with_guard: Arc::clone(&refreshed_a),
                refreshed_without_guard: Arc::clone(&refreshed_b),
            }),
        );

        let (mut wa, mut ra, task_a) = spawn_test_connection(&host, None);
        let (mut wb, mut rb, task_b) = spawn_test_connection(&host, None);
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": { "session": { "notices": true } }
            }
        });
        _ = send_test_rpc(&mut wa, &mut ra, init_req.clone()).await;
        _ = send_test_rpc(&mut wb, &mut rb, init_req).await;

        let created_a = send_test_rpc(
            &mut wa,
            &mut ra,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": { "cwd": work_a.display().to_string() }
            }),
        )
        .await;
        assert_eq!(created_a["result"]["modes"]["currentModeId"], "auto");
        let sid_b = send_test_rpc(
            &mut wb,
            &mut rb,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": { "cwd": work_b.display().to_string() }
            }),
        )
        .await["result"]["sessionId"]
            .as_str()
            .expect("sid_b")
            .to_owned();
        _ = read_test_frame(&mut ra).await;
        _ = read_test_frame(&mut rb).await;

        // 1. Force genuine `Unavailable` via `PluginClient::reload()` while session A is in `auto`.
        std::fs::write(&fail_marker, "fail").expect("write fail marker");
        assert!(guard_plugin.reload().await.is_err());
        assert!(guard_plugin.is_unavailable());

        let (saw_mode, saw_cfg, notice_msg) = collect_unavailable_updates(&mut ra).await;
        assert!(saw_mode && saw_cfg, "expected mode and config updates");
        assert!(
            notice_msg.contains("Plugin `guard` is unavailable")
                && notice_msg.contains("Session mode downgraded from auto to manual."),
            "unexpected notice: {notice_msg}"
        );
        assert_eq!(host.list_live_sessions(Some(&work_a))[0].mode, "manual");

        // 2. Recover via `PluginClient::reload()` -> `Restarted` refreshes session A only.
        std::fs::remove_file(&fail_marker).expect("remove fail marker");
        guard_plugin.reload().await.expect("reload guard plugin");
        while read_test_frame(&mut ra).await["params"]["update"]["sessionUpdate"]
            != "available_commands_update"
        {}
        assert_eq!(refreshed_a.load(Ordering::Acquire), 1);

        // Fence session B via a round-trip RPC to ensure no spurious notice or refresh arrived.
        assert!(
            !saw_spurious_lifecycle_updates(&mut wb, &mut rb, &sid_b).await,
            "unrelated session B must not receive guard updates"
        );
        assert_eq!(refreshed_b.load(Ordering::Acquire), 0);

        _ = guard_plugin.shutdown().await;
        drop(wa);
        drop(wb);
        _ = task_a.await;
        _ = task_b.await;
        host.shutdown_all().await;
    }

    async fn spawn_mock_guard_plugin(
        dir: &Path,
        fail_marker: &Path,
        lifecycle_tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
    ) -> Arc<PluginClient> {
        let manifest_path = dir.join("guard-manifest.json");
        let mut manifest = PluginManifest::new("guard", "0.1.0");
        manifest.capabilities.permission_classifier = true;
        std::fs::write(
            &manifest_path,
            serde_json::to_string(&manifest).expect("serialize manifest"),
        )
        .expect("write manifest");

        Arc::new(
            PluginClient::spawn(
                &PluginConfig {
                    name: "guard".to_owned(),
                    command: vec![
                        "sh".to_owned(),
                        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock_guard.sh")
                            .to_owned(),
                        fail_marker.display().to_string(),
                        manifest_path.display().to_string(),
                    ],
                    enabled: Some(true),
                    timeout_ms: Some(5_000),
                    startup_timeout_ms: Some(5_000),
                    env: BTreeMap::new(),
                    config: Value::Null,
                },
                Arc::new(NoopHostCallback),
            )
            .await
            .expect("spawn mock guard plugin")
            .with_lifecycle_sender(lifecycle_tx),
        )
    }

    async fn collect_unavailable_updates(
        reader: &mut BufReader<tokio::io::DuplexStream>,
    ) -> (bool, bool, String) {
        let mut saw_mode = false;
        let mut saw_cfg = false;
        let mut notice = None;
        while !(saw_mode && saw_cfg && notice.is_some()) {
            let frame = read_test_frame(reader).await;
            match frame["params"]["update"]["sessionUpdate"].as_str() {
                Some("current_mode_update")
                    if frame["params"]["update"]["currentModeId"] == "manual" =>
                {
                    saw_mode = true;
                }
                Some("config_option_update") => saw_cfg = true,
                Some("notice") => {
                    notice = frame["params"]["update"]["message"]
                        .as_str()
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
        (saw_mode, saw_cfg, notice.expect("notice"))
    }

    async fn saw_spurious_lifecycle_updates(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        session_id: &str,
    ) -> bool {
        let mut saw_update = false;
        write_test_rpc(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/set_mode",
                "params": { "sessionId": session_id, "modeId": "manual" }
            }),
        )
        .await;
        loop {
            let frame = read_test_frame(reader).await;
            if frame.get("id") == Some(&json!(3)) {
                return saw_update;
            }
            if matches!(
                frame["params"]["update"]["sessionUpdate"].as_str(),
                Some("notice" | "available_commands_update")
            ) {
                saw_update = true;
            }
        }
    }

    fn spawn_test_connection(
        host: &Arc<SessionHost>,
        extra: Option<Arc<dyn ExtraMethodHandler>>,
    ) -> (
        tokio::io::DuplexStream,
        BufReader<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let host = Arc::clone(host);
        let task =
            tokio::spawn(async move { host.serve_connection(server_in, server_out, extra).await });
        (client_in, BufReader::new(client_out), task)
    }

    struct TestAttachHandler;

    #[async_trait]
    impl ExtraMethodHandler for TestAttachHandler {
        async fn handle_method(
            &self,
            ctx: &ConnectionContext<'_>,
            method: &str,
            id: Option<Value>,
            params: Option<Value>,
        ) -> Result<ExtraMethodOutcome> {
            if method == "test/attach_observer" || method == "test/attach_interactive" {
                let sid = params
                    .as_ref()
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                    .expect("sessionId");
                let mode = if method == "test/attach_observer" {
                    AttachMode::Observer
                } else {
                    AttachMode::Interactive
                };
                _ = ctx
                    .attach_session(sid, mode, ReplayMode::None)
                    .await
                    .expect("attach client");
                if let Some(id) = id {
                    _ = ctx.writer.send_result(id, json!({ "ok": true })).await?;
                }
                return Ok(ExtraMethodOutcome::Handled);
            }
            Ok(ExtraMethodOutcome::NotFound)
        }
    }

    async fn send_test_rpc(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        req: Value,
    ) -> Value {
        write_test_rpc(writer, &req).await;
        loop {
            let v = read_test_frame(reader).await;
            if v.get("id").is_some() {
                return v;
            }
        }
    }

    async fn write_test_rpc(writer: &mut tokio::io::DuplexStream, req: &Value) {
        let mut line = serde_json::to_string(req).expect("json");
        line.push('\n');
        writer.write_all(line.as_bytes()).await.expect("write");
        writer.flush().await.expect("flush");
    }

    async fn read_test_frame(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut buf = String::new();
        let n = reader.read_line(&mut buf).await.expect("read");
        assert!(n > 0, "unexpected EOF");
        serde_json::from_str(&buf).expect("parse")
    }

    #[tokio::test]
    async fn session_host_enqueue_prompt_wakes_idle_steers_busy_and_handles_missing() {
        let dir = TempDir::new().expect("tempdir");
        let first_entered = Arc::new(Notify::new());
        let first_release = Arc::new(Notify::new());

        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(EnqueueTestFactory {
                workdir: dir.path().to_path_buf(),
                first_entered: Arc::clone(&first_entered),
                first_release: Arc::clone(&first_release),
            }),
        );

        assert_eq!(
            host.enqueue_prompt("missing-session", "hi".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );

        let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);
        _ = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            }),
        )
        .await;
        let created = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        assert_eq!(
            host.enqueue_prompt(
                &session_id,
                "skip".to_owned(),
                Some("schedule".to_owned()),
                false,
            )
            .await,
            EnqueueDelivery::SessionNotFound
        );

        let entered_wait = first_entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();

        assert_eq!(
            host.enqueue_prompt(
                &session_id,
                "scheduled task".to_owned(),
                Some("schedule".to_owned()),
                true,
            )
            .await,
            EnqueueDelivery::StartedTurn
        );
        entered_wait.await;

        assert_eq!(
            host.enqueue_prompt(
                &session_id,
                "follow-up steering".to_owned(),
                Some("schedule".to_owned()),
                false,
            )
            .await,
            EnqueueDelivery::QueuedSteering
        );

        first_release.notify_one();
        wait_for_broadcast_texts(&mut reader, &["woke-turn", "steered-turn"]).await;

        drop(writer);
        drop(reader);
        host.shutdown_all().await;
        _ = host_task.await;
    }

    #[tokio::test]
    async fn enqueue_prompt_hydrates_stopped_session_persists_turn_and_auto_closes() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));

        let session_id = "hydrated-auto-close";
        {
            let guard = lock_unpoisoned(&store);
            guard
                .create_session(
                    session_id,
                    "Prior session",
                    TEST_MODEL,
                    &workdir.display().to_string(),
                )
                .expect("create session");
            guard
                .append_message(
                    session_id,
                    &ox_core::message::Message::user("prior question"),
                )
                .expect("append user");
            guard
                .append_message(
                    session_id,
                    &ox_core::message::Message::assistant("prior answer"),
                )
                .expect("append assistant");
        }

        let captured_requests = Arc::new(Mutex::new(Vec::<Request>::new()));
        let captured_for_factory = Arc::clone(&captured_requests);
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let shutdown_for_factory = Arc::clone(&shutdown_called);

        let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.expect("hydrated session receives persisted cwd");
            let wire = Arc::new(RecordingWire {
                captured: Arc::clone(&captured_for_factory),
                reply: "hydrated reply".to_owned(),
            });
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            let flag = Arc::clone(&shutdown_for_factory);
            Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
                flag.store(true, Ordering::SeqCst);
            }))
        }));

        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(cfg, factory);
        assert_eq!(host.live_session_count(), 0);

        let closed_notify = host.session_closed_notify();
        let closed_wait = closed_notify.notified();
        tokio::pin!(closed_wait);
        closed_wait.as_mut().enable();

        assert_eq!(
            host.enqueue_prompt(
                session_id,
                "scheduled wake-up".to_owned(),
                Some("schedule:schedule-1".to_owned()),
                true,
            )
            .await,
            EnqueueDelivery::StartedTurn
        );

        tokio::time::timeout(Duration::from_secs(5), closed_wait)
            .await
            .expect("hydrated detached session should auto-close after idle");
        assert_eq!(host.live_session_count(), 0);
        assert!(
            shutdown_called.load(Ordering::SeqCst),
            "hydrated session shutdown hook must run before exiting"
        );

        let requests = lock_unpoisoned(&captured_requests);
        assert_eq!(requests.len(), 1);
        let texts: Vec<String> = requests[0].messages.iter().map(message_text).collect();
        assert_eq!(
            texts,
            vec!["prior question", "prior answer", "scheduled wake-up"]
        );

        let persisted = lock_unpoisoned(&store)
            .load_hydrated_active_messages(session_id)
            .expect("load persisted messages");
        let persisted_texts: Vec<String> = persisted.iter().map(message_text).collect();
        assert_eq!(
            persisted_texts,
            vec![
                "prior question",
                "prior answer",
                "scheduled wake-up",
                "hydrated reply",
            ]
        );
    }

    #[tokio::test]
    async fn enqueue_prompt_hydrated_session_promotes_to_persistent_when_client_attaches_mid_turn()
    {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));

        let session_id = "hydrated-promoted";
        lock_unpoisoned(&store)
            .create_session(
                session_id,
                "Promoted session",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create session");

        let first_entered = Arc::new(Notify::new());
        let first_release = Arc::new(Notify::new());
        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(EnqueueTestFactory {
                workdir: workdir.clone(),
                first_entered: Arc::clone(&first_entered),
                first_release: Arc::clone(&first_release),
            }),
        );

        let entered_wait = first_entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();

        assert_eq!(
            host.enqueue_prompt(
                session_id,
                "scheduled wake".to_owned(),
                Some("schedule:schedule-1".to_owned()),
                true,
            )
            .await,
            EnqueueDelivery::StartedTurn
        );
        entered_wait.await;
        assert_eq!(host.live_session_count(), 1);

        // Attach a client mid-turn, then detach before the turn finishes. Promotion must persist
        // so the session stays live after the turn completes.
        let (writer, _rx, _closed) = OutboundWriter::channel_with_capacity(32);
        let client_rpc = Arc::new(PendingClientRpcRegistry::new());
        let attached = host
            .attach_client(AttachClientArgs {
                client_id: 99,
                session_id,
                mode: AttachMode::Interactive,
                replay: ReplayMode::Snapshot,
                writer: &writer,
                caps: AcpClientCapabilities::default(),
                client_rpc: &client_rpc,
            })
            .await
            .expect("attach to hydrated session");
        assert_eq!(attached.session_id, session_id);
        host.detach_client(99, session_id).expect("detach client");

        first_release.notify_one();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let live = host.list_live_sessions(None);
            if live.len() == 1
                && live[0].session_id == session_id
                && live[0].state == crate::client_router::SessionActivityState::Idle
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for promoted hydrated session to settle idle"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(host.live_session_count(), 1);

        // Sending a follow-up prompt reuses the same promoted worker without re-hydrating.
        assert_eq!(
            host.enqueue_prompt(
                session_id,
                "follow-up after promotion".to_owned(),
                Some("schedule:schedule-2".to_owned()),
                true,
            )
            .await,
            EnqueueDelivery::StartedTurn
        );
        wait_for_persisted_message_count(&store, session_id, 4).await;
        assert_eq!(host.live_session_count(), 1);

        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn enqueue_prompt_concurrent_hydration_serializes_into_single_worker() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        let session_id = "hydrated-concurrent";
        lock_unpoisoned(&store)
            .create_session(
                session_id,
                "Concurrent hydration",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create session");

        let factory_calls = Arc::new(AtomicUsize::new(0));
        let factory_entered = Arc::new(Notify::new());
        let factory_release = Arc::new(Notify::new());
        let turn_entered = Arc::new(Notify::new());
        let turn_release = Arc::new(Notify::new());

        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(ConcurrentHydrationFactory {
                calls: Arc::clone(&factory_calls),
                factory_entered: Arc::clone(&factory_entered),
                factory_release: Arc::clone(&factory_release),
                turn_entered: Arc::clone(&turn_entered),
                turn_release: Arc::clone(&turn_release),
            }),
        );

        let factory_wait = factory_entered.notified();
        tokio::pin!(factory_wait);
        factory_wait.as_mut().enable();

        let host_a = Arc::clone(&host);
        let task_a = tokio::spawn(async move {
            host_a
                .enqueue_prompt(session_id, "first prompt".to_owned(), None, true)
                .await
        });
        factory_wait.await;
        assert_eq!(host.live_session_count(), 1);

        let host_b = Arc::clone(&host);
        let task_b = tokio::spawn(async move {
            host_b
                .enqueue_prompt(session_id, "second prompt".to_owned(), None, true)
                .await
        });
        tokio::task::yield_now().await;

        let turn_wait = turn_entered.notified();
        tokio::pin!(turn_wait);
        turn_wait.as_mut().enable();
        factory_release.notify_one();

        let delivery_a = task_a.await.expect("join a");
        turn_wait.await;
        let delivery_b = task_b.await.expect("join b");
        assert_eq!(factory_calls.load(Ordering::Acquire), 1);
        assert_eq!(delivery_a, EnqueueDelivery::StartedTurn);
        assert!(
            matches!(
                delivery_b,
                EnqueueDelivery::StartedTurn | EnqueueDelivery::QueuedSteering
            ),
            "second concurrent enqueue must reuse the hydrated worker: {delivery_b:?}"
        );

        let closed = host.session_closed_notify();
        let closed_wait = closed.notified();
        tokio::pin!(closed_wait);
        closed_wait.as_mut().enable();
        turn_release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), closed_wait)
            .await
            .expect("hydrated worker should auto-close after completing both prompts");
        assert_eq!(host.live_session_count(), 0);
    }

    #[tokio::test]
    async fn enqueue_prompt_hydration_lease_failure_runs_shutdown_and_clears_live_count() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        let session_id = "hydrated-lease-fail";
        lock_unpoisoned(&store)
            .create_session(
                session_id,
                "Lease failure",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create session");
        let lease_dir = SessionLeaseDir::for_db(&db_path);
        std::fs::write(lease_dir.dir(), b"not a directory").expect("obstruct lease dir");

        let shutdown_called = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::clone(&shutdown_called);
        let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.expect("hydrated cwd");
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("never")]));
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            let flag = Arc::clone(&shutdown_flag);
            Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
                flag.store(true, Ordering::SeqCst);
            }))
        }));

        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(store);
        let host = SessionHost::new(cfg, factory);

        assert_eq!(
            host.enqueue_prompt(session_id, "wake".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert!(shutdown_called.load(Ordering::SeqCst));
        assert_eq!(host.live_session_count(), 0);
    }

    #[tokio::test]
    async fn enqueue_prompt_in_flight_hydration_counts_as_live_and_bails_cleanly_on_shutdown() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        let session_id = "hydrated-shutdown-race";
        lock_unpoisoned(&store)
            .create_session(
                session_id,
                "Shutdown race",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create session");

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let shutdown_called = Arc::new(AtomicBool::new(false));

        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(store);
        let host = SessionHost::new(
            cfg,
            Arc::new(SlowHydrationFactory {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                shutdown_called: Arc::clone(&shutdown_called),
            }),
        );

        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();

        let host_for_enqueue = Arc::clone(&host);
        let enqueue_task = tokio::spawn(async move {
            host_for_enqueue
                .enqueue_prompt(session_id, "wake during shutdown".to_owned(), None, true)
                .await
        });
        entered_wait.await;
        assert_eq!(host.live_session_count(), 1);

        host.shutdown_all().await;
        release.notify_one();

        let delivery = enqueue_task.await.expect("join enqueue");
        assert_eq!(delivery, EnqueueDelivery::SessionNotFound);
        assert!(shutdown_called.load(Ordering::SeqCst));
        assert_eq!(host.live_session_count(), 0);
    }

    async fn wait_for_persisted_message_count(
        store: &Mutex<SessionStore>,
        session_id: &str,
        expected: usize,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let messages = lock_unpoisoned(store)
                .load_hydrated_active_messages(session_id)
                .expect("load messages");
            if messages.len() >= expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for persisted message count >= {expected}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    struct ConcurrentHydrationFactory {
        calls: Arc<AtomicUsize>,
        factory_entered: Arc<Notify>,
        factory_release: Arc<Notify>,
        turn_entered: Arc<Notify>,
        turn_release: Arc<Notify>,
    }

    #[async_trait]
    impl SessionFactory for ConcurrentHydrationFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.factory_entered.notify_one();
            self.factory_release.notified().await;
            let cwd = req.cwd.expect("hydrated cwd");
            let wire: Arc<dyn Wire> = Arc::new(EnqueueGatedWire {
                calls: AtomicUsize::new(0),
                first_entered: Arc::clone(&self.turn_entered),
                first_release: Arc::clone(&self.turn_release),
            });
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }
    }

    struct SlowHydrationFactory {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        shutdown_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SessionFactory for SlowHydrationFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            self.entered.notify_one();
            self.release.notified().await;
            let cwd = req.cwd.expect("hydrated cwd");
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("never")]));
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            let flag = Arc::clone(&self.shutdown_called);
            Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
                flag.store(true, Ordering::SeqCst);
            }))
        }
    }

    #[tokio::test]
    async fn enqueue_prompt_refuses_archived_missing_workdir_wake_false_and_stdio_mode() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("project");
        let deleted_dir = dir.path().join("deleted");
        std::fs::create_dir_all(&workdir).expect("create project dir");
        std::fs::create_dir_all(&deleted_dir).expect("create deleted dir");

        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        let archived_child_id = {
            let guard = lock_unpoisoned(&store);
            guard
                .create_session(
                    "stopped-ok",
                    "Stopped",
                    TEST_MODEL,
                    &workdir.display().to_string(),
                )
                .expect("create stopped-ok");
            guard
                .create_session(
                    "archived-root",
                    "Archived root",
                    TEST_MODEL,
                    &workdir.display().to_string(),
                )
                .expect("create archived-root");
            let child = guard
                .fork_session("archived-root", ox_core::session::ForkPoint::Head)
                .expect("fork child");
            guard
                .archive_session("archived-root")
                .expect("archive root");
            guard
                .create_session(
                    "missing-cwd",
                    "Missing cwd",
                    TEST_MODEL,
                    &deleted_dir.display().to_string(),
                )
                .expect("create missing-cwd");
            child.id
        };
        std::fs::remove_dir(&deleted_dir).expect("remove deleted dir");

        let mut daemon_cfg = SessionHostConfig::daemon(1024 * 1024);
        daemon_cfg.session_store = Some(Arc::clone(&store));
        let daemon_host = SessionHost::new(
            daemon_cfg,
            Arc::new(SimpleFactory {
                workdir: workdir.clone(),
            }),
        );

        assert_eq!(
            daemon_host
                .enqueue_prompt("stopped-ok", "skip".to_owned(), None, false)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert_eq!(
            daemon_host
                .enqueue_prompt("archived-root", "wake".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert_eq!(
            daemon_host
                .enqueue_prompt(&archived_child_id, "wake".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert_eq!(
            daemon_host
                .enqueue_prompt("missing-cwd", "wake".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert_eq!(daemon_host.live_session_count(), 0);

        let mut stdio_cfg = SessionHostConfig::stdio(1024 * 1024);
        stdio_cfg.session_store = Some(Arc::clone(&store));
        let stdio_host = SessionHost::new(stdio_cfg, Arc::new(SimpleFactory { workdir }));
        assert_eq!(
            stdio_host
                .enqueue_prompt("stopped-ok", "wake".to_owned(), None, true)
                .await,
            EnqueueDelivery::SessionNotFound
        );
        assert_eq!(stdio_host.live_session_count(), 0);
    }

    fn message_text(msg: &ox_core::message::Message) -> String {
        msg.content
            .iter()
            .filter_map(|block| match block {
                ox_core::message::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    }

    struct RecordingWire {
        captured: Arc<Mutex<Vec<Request>>>,
        reply: String,
    }

    #[async_trait]
    impl Wire for RecordingWire {
        async fn stream(&self, req: Request) -> std::result::Result<EventStream, ClientError> {
            lock_unpoisoned(&self.captured).push(req);
            let reply = self.reply.clone();
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(ResponseEvent::TextDelta(reply)),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ])))
        }
    }

    struct EnqueueGatedWire {
        calls: AtomicUsize,
        first_entered: Arc<Notify>,
        first_release: Arc<Notify>,
    }

    #[async_trait]
    impl Wire for EnqueueGatedWire {
        async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
            let call = self.calls.fetch_add(1, Ordering::AcqRel);
            let entered = Arc::clone(&self.first_entered);
            let release = Arc::clone(&self.first_release);
            let text = if call == 0 {
                "woke-turn"
            } else {
                "steered-turn"
            };
            let first = futures_util::stream::once(async move {
                if call == 0 {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(ResponseEvent::TextDelta(text.to_owned()))
            });
            let done =
                futures_util::stream::iter(vec![Ok(ResponseEvent::Done(StopReason::EndTurn))]);
            Ok(Box::pin(first.chain(done)))
        }
    }

    struct EnqueueTestFactory {
        workdir: PathBuf,
        first_entered: Arc<Notify>,
        first_release: Arc<Notify>,
    }

    #[async_trait]
    impl SessionFactory for EnqueueTestFactory {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
            let wire: Arc<dyn Wire> = Arc::new(EnqueueGatedWire {
                calls: AtomicUsize::new(0),
                first_entered: Arc::clone(&self.first_entered),
                first_release: Arc::clone(&self.first_release),
            });
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }
    }

    async fn wait_for_broadcast_texts(
        reader: &mut BufReader<tokio::io::DuplexStream>,
        expected: &[&str],
    ) {
        let mut seen = vec![false; expected.len()];
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        while !seen.iter().all(|flag| *flag) {
            tokio::select! {
                frame = read_test_frame(reader) => {
                    if let Some(text) = frame["params"]["update"]["content"]["text"].as_str() {
                        for (idx, needle) in expected.iter().enumerate() {
                            if text.contains(needle) {
                                seen[idx] = true;
                            }
                        }
                    }
                }
                () = &mut deadline => {
                    panic!("timed out waiting for broadcast turn updates (expected={expected:?}, seen={seen:?})");
                }
            }
        }
    }

    #[tokio::test]
    async fn session_shutdown_runs_when_lease_acquisition_fails() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(Mutex::new(
            SessionStore::open(&db_path).expect("open store"),
        ));
        // Obstruct the lease directory with a regular file so SessionLeaseDir::acquire fails.
        let lease_dir = SessionLeaseDir::for_db(&db_path);
        std::fs::write(lease_dir.dir(), b"not a directory").expect("obstruct lease dir");

        let shutdown_called = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::clone(&shutdown_called);
        let workdir = dir.path().to_path_buf();
        let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
            let flag = Arc::clone(&shutdown_flag);
            let agent = AgentTestBuilder::new(cwd)
                .wire(Arc::new(ScriptedWire::new(vec![])))
                .build();
            Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
                flag.store(true, Ordering::Release);
            }))
        }));

        let mut config = SessionHostConfig::stdio(1024 * 1024);
        config.session_store = Some(store);
        let host = Arc::new(SessionHost::new(config, factory));
        let (mut writer, mut reader, conn_task) = spawn_test_connection(&host, None);

        write_test_rpc(
            &mut writer,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
        _ = read_test_frame(&mut reader).await;

        write_test_rpc(
            &mut writer,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
        )
        .await;
        let resp = read_test_frame(&mut reader).await;
        assert_eq!(resp["id"], 2);
        assert!(
            resp["error"].is_object(),
            "obstructed lease dir must return an RPC error: {resp}"
        );
        assert!(
            shutdown_called.load(Ordering::Acquire),
            "on_shutdown must run when lease acquisition fails"
        );

        drop(writer);
        conn_task.await.expect("join").expect("ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn late_attaching_notices_client_receives_notice_updates() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().to_path_buf();
        let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
            let agent = AgentTestBuilder::new(cwd)
                .wire(Arc::new(ScriptedWire::new(vec![])))
                .build();
            Ok(AcpSession::new(agent))
        }));

        let config = SessionHostConfig::daemon(1024 * 1024);
        let host = Arc::new(SessionHost::new(config, factory));

        // Client 1 creates the session with `session.notices = false`.
        let (mut w1, mut r1, conn1) = spawn_test_connection(&host, None);
        write_test_rpc(
            &mut w1,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientCapabilities": {
                        "_meta": { "session": { "notices": false } }
                    }
                }
            }),
        )
        .await;
        _ = read_test_frame(&mut r1).await;

        write_test_rpc(
            &mut w1,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
        )
        .await;
        let new_resp = read_test_frame(&mut r1).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        // Drain initial `available_commands_update`.
        _ = read_test_frame(&mut r1).await;

        // Client 2 attaches later with `session.notices = true`.
        let (c2_writer, mut c2_rx, _c2_closed) = OutboundWriter::channel();
        let c2_rpc = Arc::new(PendingClientRpcRegistry::new());
        let c2_caps = AcpClientCapabilities {
            session: ClientSessionCapabilities {
                notices: true,
                ..ClientSessionCapabilities::default()
            },
            ..AcpClientCapabilities::default()
        };
        host.attach_client(AttachClientArgs {
            client_id: 99,
            session_id: &session_id,
            mode: AttachMode::Observer,
            replay: ReplayMode::None,
            writer: &c2_writer,
            caps: c2_caps,
            client_rpc: &c2_rpc,
        })
        .await
        .expect("attach client 2");

        // Publish a plugin notice: worker must query attached capabilities dynamically and emit it.
        host.publish_plugin_notice(
            Some(std::slice::from_ref(&session_id)),
            &PluginNoticeEvent {
                plugin_name: "demo".to_owned(),
                params: ox_protocol::plugin::HostNoticeParams {
                    key: "status".to_owned(),
                    severity: ox_core::plugin::PluginNoticeSeverity::Info,
                    message: Some("late notice".to_owned()),
                    session_id: Some(session_id.clone()),
                    started_at_ms: None,
                },
            },
        );

        let raw = tokio::time::timeout(Duration::from_secs(2), c2_rx.recv())
            .await
            .expect("client 2 receives notice before timeout")
            .expect("notice frame");
        let frame: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(frame["params"]["update"]["sessionUpdate"], "notice");
        assert_eq!(frame["params"]["update"]["message"], "late notice");

        drop(w1);
        conn1.await.expect("join").expect("ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn session_close_if_last_client_detaches_multi_client_and_closes_when_last() {
        let dir = TempDir::new().expect("tempdir");
        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
        let (mut c2_w, mut c2_r, c2_task) =
            spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

        let created = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        let attached = send_test_rpc(
            &mut c2_w,
            &mut c2_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test/attach_interactive",
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        assert!(attached.get("result").is_some());
        assert_eq!(host.live_session_count(), 1);
        assert_eq!(host.list_live_sessions(None)[0].attached_clients, 2);

        // Client 1 closes with `ifLastClient: true`: detaches only, leaving session live for c2.
        let close1 = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": SESSION_CLOSE_METHOD,
                "params": { "sessionId": session_id, "ifLastClient": true }
            }),
        )
        .await;
        let res1: SessionCloseResult =
            serde_json::from_value(close1["result"].clone()).expect("decode close1");
        assert_eq!(
            res1,
            SessionCloseResult {
                closed: false,
                detached: true,
                remaining_clients: 1,
            }
        );
        assert_eq!(host.live_session_count(), 1);
        assert_eq!(host.list_live_sessions(None)[0].attached_clients, 1);

        // Client 2 is now the last attached client: `ifLastClient: true` closes the session.
        let close2 = send_test_rpc(
            &mut c2_w,
            &mut c2_r,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": SESSION_CLOSE_METHOD,
                "params": { "sessionId": session_id, "ifLastClient": true }
            }),
        )
        .await;
        let res2: SessionCloseResult =
            serde_json::from_value(close2["result"].clone()).expect("decode close2");
        assert_eq!(
            res2,
            SessionCloseResult {
                closed: true,
                detached: false,
                remaining_clients: 0,
            }
        );
        assert_eq!(host.live_session_count(), 0);

        drop(c1_w);
        drop(c2_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        c2_task.await.expect("c2 join").expect("c2 ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn session_close_without_if_last_client_closes_unconditionally() {
        let dir = TempDir::new().expect("tempdir");
        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
        let (mut c2_w, mut c2_r, c2_task) =
            spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

        let created = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        let attached = send_test_rpc(
            &mut c2_w,
            &mut c2_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test/attach_interactive",
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        assert!(attached.get("result").is_some());

        let close = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": SESSION_CLOSE_METHOD,
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        let res: SessionCloseResult =
            serde_json::from_value(close["result"].clone()).expect("decode close");
        assert_eq!(
            res,
            SessionCloseResult {
                closed: true,
                detached: false,
                remaining_clients: 0,
            }
        );
        assert_eq!(host.live_session_count(), 0);

        drop(c1_w);
        drop(c2_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        c2_task.await.expect("c2 join").expect("c2 ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn session_inject_context_persists_replays_and_feeds_next_prompt() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
        ));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let host = spawn_capturing_inject_host(&dir, &store, &captured);
        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);

        let init = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            rpc_req(1, "initialize", &json!({ "protocolVersion": 1 })),
        )
        .await;
        assert_eq!(
            init["result"]["agentCapabilities"]["_meta"]["injectContext"],
            json!(true)
        );

        let cwd = dir.path().display().to_string();
        let created = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            rpc_req(2, "session/new", &json!({ "cwd": cwd })),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        let empty_err = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            rpc_req(
                3,
                SESSION_INJECT_CONTEXT_METHOD,
                &json!({ "sessionId": session_id, "content": "  \n\t " }),
            ),
        )
        .await;
        assert_eq!(empty_err["error"]["code"], INVALID_PARAMS);

        let injected_text = indoc! {"
            $ echo hi
            (exit 0)
            hi"
        };
        let resp = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            rpc_req(
                4,
                SESSION_INJECT_CONTEXT_METHOD,
                &json!({ "sessionId": session_id, "content": injected_text }),
            ),
        )
        .await;
        let result: SessionInjectContextResult =
            serde_json::from_value(resp["result"].clone()).expect("decode inject result");
        assert_eq!(result, SessionInjectContextResult { message_count: 1 });
        assert_session_title(&store, &session_id, super::DEFAULT_ACP_SESSION_TITLE);
        assert_eq!(host.list_live_sessions(None)[0].title, None);

        assert_snapshot_replays_user_message(&host, &session_id, injected_text).await;

        let prompt_resp = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            rpc_req(
                5,
                "session/prompt",
                &json!({
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "explain this" }]
                }),
            ),
        )
        .await;
        assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

        assert_eq!(
            *lock_unpoisoned(&captured),
            vec![vec![
                ox_core::message::Message::user(injected_text),
                ox_core::message::Message::user("explain this"),
            ]]
        );
        let persisted = lock_unpoisoned(&store)
            .load_hydrated_active_messages(&session_id)
            .expect("load persisted");
        assert_eq!(
            persisted,
            vec![
                ox_core::message::Message::user(injected_text),
                ox_core::message::Message::user("explain this"),
                ox_core::message::Message::assistant("explained"),
            ]
        );
        assert_session_title(&store, &session_id, "explain this");

        drop(c1_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        host.shutdown_all().await;
    }

    fn spawn_capturing_inject_host(
        dir: &TempDir,
        store: &Arc<Mutex<SessionStore>>,
        captured: &Arc<Mutex<Vec<Vec<ox_core::message::Message>>>>,
    ) -> Arc<SessionHost> {
        struct CapturingWire {
            captured: Arc<Mutex<Vec<Vec<ox_core::message::Message>>>>,
        }

        #[async_trait]
        impl Wire for CapturingWire {
            async fn stream(&self, req: Request) -> std::result::Result<EventStream, ClientError> {
                lock_unpoisoned(&self.captured).push(req.messages);
                let events = vec![
                    Ok(ResponseEvent::TextDelta("explained".to_owned())),
                    Ok(ResponseEvent::Done(StopReason::EndTurn)),
                ];
                Ok(Box::pin(futures_util::stream::iter(events)))
            }
        }

        let wire_captured = Arc::clone(captured);
        let workdir = dir.path().to_path_buf();
        let mut cfg = SessionHostConfig::daemon(1024 * 1024);
        cfg.session_store = Some(Arc::clone(store));
        SessionHost::new(
            cfg,
            Arc::new(ClosureSessionFactory(move |_req| {
                let wire = Arc::new(CapturingWire {
                    captured: Arc::clone(&wire_captured),
                });
                let agent = AgentTestBuilder::new(workdir.clone()).wire(wire).build();
                Ok(AcpSession::new(agent))
            })),
        )
    }

    fn rpc_req(id: u64, method: &str, params: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn assert_session_title(store: &Mutex<SessionStore>, session_id: &str, expected: &str) {
        let title = lock_unpoisoned(store)
            .get_session(session_id)
            .expect("get session")
            .expect("session record")
            .title;
        assert_eq!(title, expected);
    }

    async fn assert_snapshot_replays_user_message(
        host: &SessionHost,
        session_id: &str,
        expected_text: &str,
    ) {
        let (writer, mut rx, _closed) = super::OutboundWriter::channel();
        let rpc = Arc::new(PendingClientRpcRegistry::new());
        let outcome = host
            .attach_client(AttachClientArgs {
                client_id: 99,
                session_id,
                mode: AttachMode::Observer,
                replay: ReplayMode::Snapshot,
                writer: &writer,
                caps: AcpClientCapabilities::default(),
                client_rpc: &rpc,
            })
            .await
            .expect("snapshot attach");
        assert_eq!(outcome.replayed_from, "snapshot");
        let raw = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("replay frame timeout")
            .expect("replay frame");
        let frame: Value = serde_json::from_str(&raw).expect("parse replay frame");
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(frame["params"]["update"]["content"]["text"], expected_text);
    }

    #[tokio::test]
    async fn session_inject_context_rejects_while_turn_is_running() {
        struct BlockingWire {
            started: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl Wire for BlockingWire {
            async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                let stream = futures_util::stream::once(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(ResponseEvent::Done(StopReason::EndTurn))
                });
                Ok(Box::pin(stream))
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let wire_started = Arc::clone(&started);
        let wire_release = Arc::clone(&release);
        let workdir = dir.path().to_path_buf();

        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(ClosureSessionFactory(move |_req| {
                let wire = Arc::new(BlockingWire {
                    started: Arc::clone(&wire_started),
                    release: Arc::clone(&wire_release),
                });
                let agent = AgentTestBuilder::new(workdir.clone()).wire(wire).build();
                Ok(AcpSession::new(agent))
            })),
        );

        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
        let created = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        write_test_rpc(
            &mut c1_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "hold turn" }]
                }
            }),
        )
        .await;
        started.notified().await;

        let busy_err = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": SESSION_INJECT_CONTEXT_METHOD,
                "params": { "sessionId": session_id, "content": "while busy" }
            }),
        )
        .await;
        assert_eq!(busy_err["error"]["code"], INVALID_REQUEST);
        assert_eq!(
            busy_err["error"]["message"],
            "cannot inject context while a turn is running"
        );

        release.notify_one();
        loop {
            let frame = read_test_frame(&mut c1_r).await;
            if frame.get("id") == Some(&json!(2)) {
                assert_eq!(frame["result"]["stopReason"], "end_turn");
                break;
            }
        }

        drop(c1_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        host.shutdown_all().await;
    }

    #[tokio::test]
    async fn invoke_plugin_command_forwards_render_context_privately_for_interactive_and_observer()
    {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().to_path_buf();
        let (plugin, captured) = spawn_stats_view_plugin().await;

        let plugin_for_factory = Arc::clone(&plugin);
        let host = SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
                let mut agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| workdir.clone()))
                    .wire(Arc::new(ScriptedWire::from_turns([])))
                    .build();
                agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
                    Arc::clone(&plugin_for_factory),
                ]))));
                Ok(AcpSession::new(agent))
            })),
        );

        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
        let (mut obs_w, mut obs_r, obs_task) =
            spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

        let created = send_test_rpc(
            &mut c1_w,
            &mut c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": dir.path().display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        // Drain initial `available_commands_update` on c1.
        _ = read_test_frame(&mut c1_r).await;

        let attached = send_test_rpc(
            &mut obs_w,
            &mut obs_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test/attach_observer",
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        assert!(attached.get("result").is_some());

        let render_c1 = json!({ "width": 100, "height": 28 });
        let result1 = invoke_stats_rpc(&mut c1_w, &mut c1_r, &session_id, "week", &render_c1).await;
        assert_eq!(result1.mode, PluginCommandOutputMode::Markdown);
        assert_eq!(result1.content, "# Stats");
        assert_eq!(result1.view.as_ref().expect("view")["title"], "Stats");
        assert!(!result1.manifest_refreshed);

        // Observer can invoke `_session/invoke_plugin_command` privately, and the very next frame
        // on `obs_r` must be its own response (proving c1's call emitted zero broadcasts).
        let render_obs = json!({ "width": 80, "height": 20 });
        write_test_rpc(
            &mut obs_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                "params": {
                    "sessionId": session_id,
                    "plugin": "ox-plugin-stats",
                    "command": "/stats",
                    "args": "day",
                    "render": render_obs,
                }
            }),
        )
        .await;
        let first_obs_frame = read_test_frame(&mut obs_r).await;
        assert_eq!(
            first_obs_frame["id"], 2,
            "expected direct observer response with no prior broadcast, got {first_obs_frame}"
        );
        let result_obs: SessionInvokePluginCommandResult =
            serde_json::from_value(first_obs_frame["result"].clone())
                .expect("decode observer result");
        assert_eq!(result_obs.view.as_ref().expect("view")["title"], "Stats");

        let calls = lock_unpoisoned(&captured).clone();
        assert_eq!(
            calls,
            vec![
                ("week".to_owned(), Some(render_c1)),
                ("day".to_owned(), Some(render_obs)),
            ]
        );

        drop(c1_w);
        drop(obs_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        obs_task.await.expect("obs join").expect("obs ok");
        host.shutdown_all().await;
        _ = plugin.shutdown().await;
    }

    #[tokio::test]
    async fn invoke_plugin_command_handles_validation_errors_manifest_refresh_and_observer_cancel()
    {
        let dir = TempDir::new().expect("tempdir");
        let started_slow = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let (plugin, _) = spawn_stats_view_plugin_with_hooks(
            Some(Arc::clone(&started_slow)),
            Some(Arc::clone(&release_slow)),
        )
        .await;
        let refreshed_count = Arc::new(AtomicUsize::new(0));
        let host = build_stats_plugin_host(
            dir.path().to_path_buf(),
            Arc::clone(&plugin),
            Some(Arc::clone(&refreshed_count)),
        );
        let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
        let (mut obs_w, mut obs_r, obs_task) =
            spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

        let session_id =
            open_session_with_observer(dir.path(), &mut c1_w, &mut c1_r, &mut obs_w, &mut obs_r)
                .await;

        assert_invoke_plugin_validation_and_error(&mut c1_w, &mut c1_r, &session_id).await;

        // Manifest refresh triggers RefreshPluginManifest and broadcasts available_commands_update.
        let refresh =
            invoke_stats_rpc(&mut c1_w, &mut c1_r, &session_id, "refresh", &Value::Null).await;
        assert!(refresh.manifest_refreshed);
        let update = read_test_frame(&mut c1_r).await;
        assert_eq!(
            update["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        assert_eq!(refreshed_count.load(Ordering::Acquire), 1);

        // Observer `$/cancel_request` cancels its own in-flight plugin command.
        write_test_rpc(
            &mut obs_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 42,
                "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                "params": {
                    "sessionId": session_id,
                    "plugin": "ox-plugin-stats",
                    "command": "stats",
                    "args": "slow"
                }
            }),
        )
        .await;
        started_slow.notified().await;
        write_test_rpc(
            &mut obs_w,
            &json!({
                "jsonrpc": "2.0",
                "method": "$/cancel_request",
                "params": { "requestId": 42 }
            }),
        )
        .await;
        let cancel_resp = loop {
            let frame = read_test_frame(&mut obs_r).await;
            if frame.get("id") == Some(&json!(42)) {
                break frame;
            }
        };
        assert!(
            cancel_resp["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("cancelled")),
            "expected cancellation error, got {cancel_resp}"
        );
        release_slow.notify_one();

        drop(c1_w);
        drop(obs_w);
        c1_task.await.expect("c1 join").expect("c1 ok");
        obs_task.await.expect("obs join").expect("obs ok");
        host.shutdown_all().await;
        _ = plugin.shutdown().await;
    }

    fn build_stats_plugin_host(
        workdir: PathBuf,
        plugin: Arc<PluginClient>,
        refreshed_count: Option<Arc<AtomicUsize>>,
    ) -> Arc<SessionHost> {
        SessionHost::new(
            SessionHostConfig::daemon(1024 * 1024),
            Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
                let mut agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| workdir.clone()))
                    .wire(Arc::new(ScriptedWire::from_turns([])))
                    .build();
                agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
                    Arc::clone(&plugin),
                ]))));
                let mut session = AcpSession::new(agent);
                if let Some(ref counter) = refreshed_count {
                    let refreshed = Arc::clone(counter);
                    session = session.with_on_plugin_manifest_refresh(move |_, name, _| {
                        if name == "ox-plugin-stats" {
                            refreshed.fetch_add(1, Ordering::AcqRel);
                        }
                    });
                }
                Ok(session)
            })),
        )
    }

    async fn open_session_with_observer(
        cwd: &Path,
        c1_w: &mut tokio::io::DuplexStream,
        c1_r: &mut BufReader<tokio::io::DuplexStream>,
        obs_w: &mut tokio::io::DuplexStream,
        obs_r: &mut BufReader<tokio::io::DuplexStream>,
    ) -> String {
        let created = send_test_rpc(
            c1_w,
            c1_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": { "cwd": cwd.display().to_string() }
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        _ = read_test_frame(c1_r).await;
        _ = send_test_rpc(
            obs_w,
            obs_r,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test/attach_observer",
                "params": { "sessionId": session_id }
            }),
        )
        .await;
        session_id
    }

    async fn assert_invoke_plugin_validation_and_error(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        session_id: &str,
    ) {
        for (bad_plugin, bad_cmd, expected_substr) in [
            ("   ", "stats", "plugin name must not be empty"),
            ("ox-plugin-stats", " / ", "command name must not be empty"),
        ] {
            let err_resp = send_test_rpc(
                writer,
                reader,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                    "params": { "sessionId": session_id, "plugin": bad_plugin, "command": bad_cmd }
                }),
            )
            .await;
            let msg = err_resp["error"]["message"].as_str().unwrap_or("");
            assert!(msg.contains(expected_substr), "got {err_resp}");
        }
        let fail_resp = send_test_rpc(
            writer,
            reader,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                "params": {
                    "sessionId": session_id,
                    "plugin": "ox-plugin-stats",
                    "command": "stats",
                    "args": "fail"
                }
            }),
        )
        .await;
        assert!(
            fail_resp["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("plugin boom")),
            "got {fail_resp}"
        );
    }

    async fn invoke_stats_rpc(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        session_id: &str,
        args: &str,
        render_ctx: &Value,
    ) -> SessionInvokePluginCommandResult {
        let resp = send_test_rpc(
            writer,
            reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                "params": {
                    "sessionId": session_id,
                    "plugin": "ox-plugin-stats",
                    "command": "stats",
                    "args": args,
                    "render": render_ctx,
                }
            }),
        )
        .await;
        serde_json::from_value(resp["result"].clone()).expect("decode invoke result")
    }

    async fn spawn_stats_view_plugin()
    -> (Arc<PluginClient>, Arc<Mutex<Vec<(String, Option<Value>)>>>) {
        spawn_stats_view_plugin_with_hooks(None, None).await
    }

    async fn spawn_stats_view_plugin_with_hooks(
        started_slow: Option<Arc<Notify>>,
        release_slow: Option<Arc<Notify>>,
    ) -> (Arc<PluginClient>, Arc<Mutex<Vec<(String, Option<Value>)>>>) {
        let captured = Arc::new(Mutex::new(Vec::<(String, Option<Value>)>::new()));
        let captured_plugin = Arc::clone(&captured);

        let mut manifest = PluginManifest::new("ox-plugin-stats", "0.1.0");
        manifest.commands.push(PluginCommand {
            name: "stats".to_owned(),
            description: "Show usage stats".to_owned(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let manifest_init = manifest.clone();
        let plugin = Arc::new(
            ScriptedPlugin::from_peer(
                Value::Null,
                None,
                Arc::new(NoopHostCallback),
                move |mut peer| {
                    let manifest_init = manifest_init.clone();
                    let captured_plugin = Arc::clone(&captured_plugin);
                    let started_slow = started_slow.clone();
                    let release_slow = release_slow.clone();
                    async move {
                        while let Some(msg) = peer.read_message().await {
                            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                                continue;
                            };
                            let id = msg.get("id").cloned().unwrap_or(Value::Null);
                            match method {
                                "initialize" => {
                                    peer.respond_ok(
                                        &id,
                                        serde_json::to_value(&manifest_init)
                                            .expect("serialize manifest"),
                                    )
                                    .await;
                                }
                                "command/invoke" => {
                                    handle_stats_view_invoke(
                                        &mut peer,
                                        &id,
                                        &msg,
                                        &manifest_init,
                                        &captured_plugin,
                                        started_slow.as_ref(),
                                        release_slow.as_ref(),
                                    )
                                    .await;
                                }
                                "command/list" => {
                                    peer.respond_ok(
                                        &id,
                                        serde_json::to_value(&manifest_init.commands)
                                            .expect("commands"),
                                    )
                                    .await;
                                }
                                "shutdown" => {
                                    peer.respond_ok(&id, json!({})).await;
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                },
            )
            .await
            .expect("spawn scripted plugin"),
        );
        (plugin, captured)
    }

    async fn handle_stats_view_invoke(
        peer: &mut ox_core::test_support::PluginPeer,
        id: &Value,
        msg: &Value,
        manifest: &PluginManifest,
        captured: &Mutex<Vec<(String, Option<Value>)>>,
        started_slow: Option<&Arc<Notify>>,
        release_slow: Option<&Arc<Notify>>,
    ) {
        let args = msg["params"]["args"].as_str().unwrap_or("").to_owned();
        let render = msg["params"]["context"].get("render").cloned();
        lock_unpoisoned(captured).push((args.clone(), render.clone()));
        match args.as_str() {
            "fail" => {
                peer.respond_err(id, &RpcError::new(-32000, "plugin boom"))
                    .await;
            }
            "refresh" => {
                peer.respond_ok(
                    id,
                    json!({
                        "mode": "system",
                        "content": "Refreshed",
                        "manifest": manifest,
                    }),
                )
                .await;
            }
            "slow" => {
                if let Some(notify) = started_slow {
                    notify.notify_one();
                }
                if let Some(gate) = release_slow {
                    gate.notified().await;
                }
                peer.respond_ok(id, json!({ "mode": "system", "content": "late" }))
                    .await;
            }
            _ => {
                peer.respond_ok(
                    id,
                    json!({
                        "mode": "markdown",
                        "content": "# Stats",
                        "view": {
                            "title": "Stats",
                            "tabs": [{
                                "id": "overview",
                                "label": "Overview",
                                "lines": [format!("render={render:?}")]
                            }]
                        }
                    }),
                )
                .await;
            }
        }
    }

    struct ClosureSessionFactory<F>(F);

    #[async_trait]
    impl<F> SessionFactory for ClosureSessionFactory<F>
    where
        F: Fn(AcpSessionRequest) -> Result<AcpSession> + Send + Sync + 'static,
    {
        async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
            (self.0)(req)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_list_does_not_block_current_thread_runtime_while_store_mutex_is_held() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        lock_unpoisoned(&store)
            .create_session(
                "listed-1",
                "Listed",
                TEST_MODEL,
                &dir.path().to_string_lossy(),
            )
            .expect("seed session");

        let mut cfg = SessionHostConfig::stdio(1024 * 1024);
        cfg.session_store = Some(Arc::clone(&store));
        let host = SessionHost::new(
            cfg,
            Arc::new(SimpleFactory {
                workdir: dir.path().to_path_buf(),
            }),
        );

        let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);
        let init = send_test_rpc(
            &mut writer,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            }),
        )
        .await;
        assert!(init.get("result").is_some());

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held_store = Arc::clone(&store);
        let blocker = std::thread::spawn(move || {
            let _guard = lock_unpoisoned(&held_store);
            locked_tx.send(()).expect("signal store locked");
            release_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for release");
        });
        locked_rx.recv().expect("store mutex locked");

        write_test_rpc(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/list",
                "params": {}
            }),
        )
        .await;

        let (sibling_tx, sibling_rx) = tokio::sync::oneshot::channel();
        let sibling = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            _ = sibling_tx.send(());
        });

        tokio::time::timeout(Duration::from_secs(2), sibling_rx)
            .await
            .expect("sibling task must complete while store mutex is held")
            .expect("sibling task sent completion");
        sibling.await.expect("join sibling task");

        release_tx.send(()).expect("release store mutex");
        blocker.join().expect("join blocker thread");

        let listed = tokio::time::timeout(Duration::from_secs(2), read_test_frame(&mut reader))
            .await
            .expect("session/list must complete after store mutex is released");
        assert_eq!(listed["id"], json!(2));
        let sessions = listed["result"]["sessions"]
            .as_array()
            .expect("sessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], json!("listed-1"));

        drop(writer);
        drop(reader);
        host_task.await.expect("join host task").expect("host ok");
    }
}
