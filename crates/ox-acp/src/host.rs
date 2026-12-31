//! Multi-client ACP session host supporting concurrent attachments, event replay, permission
//! arbitration, and dynamic client capability routing.

mod connection;
mod lifecycle;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::future::join_all;
use ox_core::agent::CancellationToken;
use ox_core::message::Message;
use ox_core::plugin::{PluginLifecycleEvent, PluginNoticeEvent};
use ox_core::session::SessionStore;
use ox_jsonrpc::RpcError;
use ox_protocol::plugin::EnqueueDelivery;
use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use self::connection::ClientConnection;
use crate::AcpSessionRequest;
use crate::capability_router::CapabilityRouter;
use crate::client_router::{
    AttachMode, AttachedClientRouter, DetachedPermissionPolicy, SessionActivityState,
};
use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
use crate::event_bus::{ClientId, ReplayMode, ReplayStrategy, SessionEventBus};
use crate::server::protocol::AcpClientCapabilities;
use crate::server::replay::replay_session_history;
use crate::session_worker::{QueuedPrompt, SessionCommand, SessionHandle, SessionRuntimeMeta};
use crate::updates::build_usage_update;
use crate::writer::{OutboundWriter, WriteStatus, run_writer_loop_until};

const DEFAULT_ACP_SESSION_TITLE: &str = "ACP session";

/// Async factory constructing an [`AcpSession`](crate::AcpSession) for each `session/new`,
/// `session/load`, `session/resume`, or `session/fork` request.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    /// Creates a new [`AcpSession`](crate::AcpSession) for `req`.
    async fn create_session(&self, req: AcpSessionRequest) -> Result<crate::AcpSession>;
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
    client_caps: AcpClientCapabilities,
    client_rpc: &'a Arc<PendingClientRpcRegistry>,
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
    attach_pin: Arc<()>,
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

struct AttachPin {
    pin: Option<Arc<()>>,
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<SessionCommand>>,
}

impl AttachPin {
    fn new(pin: Arc<()>, cmd_tx: tokio::sync::mpsc::UnboundedSender<SessionCommand>) -> Self {
        Self {
            pin: Some(pin),
            cmd_tx: Some(cmd_tx),
        }
    }

    fn defuse(&mut self) {
        self.cmd_tx = None;
    }
}

impl Drop for AttachPin {
    fn drop(&mut self) {
        // Release the pin before notifying the worker so `Arc::strong_count` is already back
        // to 1 when `make_auto_close_claim_hook` runs.
        self.pin = None;
        if let Some(cmd_tx) = self.cmd_tx.take() {
            _ = cmd_tx.send(SessionCommand::CheckAutoClose);
        }
    }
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

impl HostState {
    fn retire_task(&mut self, session_id: String, join: JoinHandle<()>) {
        self.closing_tasks.retain(|_, handles| {
            handles.retain(|handle| !handle.is_finished());
            !handles.is_empty()
        });
        self.closing_tasks.entry(session_id).or_default().push(join);
    }
}

struct AttachClientArgs<'a> {
    client_id: ClientId,
    session_id: &'a str,
    mode: AttachMode,
    replay: ReplayMode,
    writer: &'a OutboundWriter,
    caps: AcpClientCapabilities,
    client_rpc: &'a Arc<PendingClientRpcRegistry>,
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

    /// Returns the number of connected clients currently attached to at least one live session.
    #[must_use]
    pub fn attached_client_count(&self) -> usize {
        lock_unpoisoned(&self.state)
            .client_attachments
            .values()
            .filter(|sessions| !sessions.is_empty())
            .count()
    }

    pub(super) fn available_commands_update(&self, session_id: &str) -> Option<Value> {
        let runtime_meta = {
            let guard = lock_unpoisoned(&self.state);
            guard
                .sessions
                .get(session_id)
                .map(|hosted| Arc::clone(&hosted.runtime_meta))
        }?;
        let update = lock_unpoisoned(&runtime_meta)
            .available_commands_update
            .clone();
        Some(update)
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
        steer_if_busy: bool,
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
            steer_if_busy,
            hydrated = existing_tx.is_none(),
            "enqueuing plugin prompt"
        );

        if let Some(cmd_tx) = existing_tx
            && let Some(delivery) =
                send_enqueue_prompt(&cmd_tx, prompt.clone(), wake_if_idle, steer_if_busy).await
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
        send_enqueue_prompt(&cmd_tx, prompt, true, steer_if_busy)
            .await
            .unwrap_or(EnqueueDelivery::SessionNotFound)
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
    async fn attach_client(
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
        let (event_bus, client_router, capability_router, runtime_meta, mut attach_pin) = {
            let guard = lock_unpoisoned(&self.state);
            let Some(hosted) = guard.sessions.get(session_id) else {
                return Err(RpcError::invalid_params(format!(
                    "unknown live session `{session_id}`"
                )));
            };
            // Pin the session against idle auto-close while replay and promotion run; only clear
            // `auto_close_when_idle_detached` once attach commits in `record_attached_session`.
            let attach_pin =
                AttachPin::new(Arc::clone(&hosted.attach_pin), hosted.handle.cmd_tx.clone());
            (
                Arc::clone(&hosted.event_bus),
                Arc::clone(&hosted.client_router),
                Arc::clone(&hosted.capability_router),
                Arc::clone(&hosted.runtime_meta),
                attach_pin,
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
        attach_pin.defuse();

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
                    if replay_session_history(
                        writer,
                        session_id,
                        &tools,
                        &workdir,
                        &committed_messages,
                    )
                    .await
                        == WriteStatus::Closed
                    {
                        event_bus.unsubscribe(client_id);
                        return Err(RpcError::internal_error(
                            "client stream closed during snapshot replay",
                        ));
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
                let (
                    latest_context_tokens,
                    context_window,
                    cumulative_cost_micros,
                    available_commands_update,
                ) = {
                    let meta = lock_unpoisoned(runtime_meta);
                    (
                        meta.latest_context_tokens,
                        meta.context_window,
                        meta.cumulative_cost_micros,
                        meta.available_commands_update.clone(),
                    )
                };
                if latest_context_tokens > 0 || cumulative_cost_micros.is_some() {
                    let usage_update = build_usage_update(
                        latest_context_tokens,
                        context_window,
                        cumulative_cost_micros,
                    );
                    send_snapshot_update(writer, event_bus, client_id, session_id, usage_update)
                        .await?;
                }
                send_snapshot_update(
                    writer,
                    event_bus,
                    client_id,
                    session_id,
                    available_commands_update,
                )
                .await?;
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
        let Some(hosted) = guard
            .sessions
            .get_mut(session_id)
            .filter(|hosted| Arc::ptr_eq(&hosted.event_bus, event_bus))
        else {
            event_bus.unsubscribe(client_id);
            return Err(RpcError::invalid_params(format!(
                "session `{session_id}` closed during attach"
            )));
        };
        hosted.auto_close_when_idle_detached = false;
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
        let conn = ClientConnection::new(
            client_id,
            Arc::clone(self),
            reader,
            outbound,
            output_closed.clone(),
            extra_handler,
        );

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
        lock_unpoisoned(&self.state).retire_task(session_id, join);
    }
}

fn canonical_workdir(path: &Path) -> String {
    SessionStore::normalize_working_dir(&path.display().to_string())
}

async fn send_enqueue_prompt(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    prompt: String,
    wake_if_idle: bool,
    steer_if_busy: bool,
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
            steer_if_busy,
            wake_if_idle,
            delivery_tx: Some(delivery_tx),
        })
        .ok()?;
    delivery_rx.await.ok()
}

async fn send_snapshot_update(
    writer: &OutboundWriter,
    event_bus: &SessionEventBus,
    client_id: ClientId,
    session_id: &str,
    update: Value,
) -> std::result::Result<(), RpcError> {
    match writer.send_session_update(session_id, update).await {
        Ok(WriteStatus::Written) => Ok(()),
        Ok(WriteStatus::Closed) => {
            event_bus.unsubscribe(client_id);
            Err(RpcError::internal_error(
                "client stream closed during snapshot replay",
            ))
        }
        Err(err) => {
            event_bus.unsubscribe(client_id);
            Err(RpcError::internal_error(format!(
                "failed to replay session snapshot: {err}"
            )))
        }
    }
}

#[cfg(test)]
mod tests;
