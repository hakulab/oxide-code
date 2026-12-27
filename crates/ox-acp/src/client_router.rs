//! Multi-client permission and elicitation arbitration router for hosted ACP sessions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::elicitation::{
    ElicitationError, ElicitationHandler, ElicitationMode, ElicitationOutcome, ElicitationRequest,
    validate_form_schema,
};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_jsonrpc::{Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse};
use ox_sys::sync::lock_unpoisoned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::ACP_CANCEL_REQUEST_METHOD;
use crate::event_bus::ClientId;
use crate::permissions::{PendingAcpPermission, classify_tool_kind, format_tool_title};
use crate::server::protocol::AcpClientCapabilities;
use crate::session_worker::{ClientSessionCapabilities, PermissionOption, permission_options_for};
use crate::updates::extract_tool_locations;
use crate::writer::{OutboundWriter, TrySendStatus, WriteStatus};

/// Prefix applied to all server-originated permission request IDs.
pub(crate) const PERMISSION_RPC_ID_PREFIX: &str = "ox-perm-";

/// Prefix applied to all server-originated elicitation request IDs.
pub(crate) const ELICITATION_RPC_ID_PREFIX: &str = "ox-elicit-";

/// Client attachment mode for a hosted session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachMode {
    /// Receives updates and participates in permission and elicitation prompts.
    #[default]
    Interactive,
    /// Read-only observer receiving updates without permission or elicitation prompts.
    Observer,
}

impl AttachMode {
    /// Returns the wire string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Observer => "observer",
        }
    }
}

/// Policy for permission and elicitation prompts when zero interactive clients are attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedPermissionPolicy {
    /// Park the prompt until an interactive client attaches and responds, or until the optional
    /// timeout elapses (`None` or `Duration::ZERO` waits indefinitely). Fails closed on timeout.
    ParkWithTimeout(Option<Duration>),
    /// Immediately deny permissions and cancel elicitations when detached.
    Deny,
}

impl Default for DetachedPermissionPolicy {
    fn default() -> Self {
        Self::ParkWithTimeout(Some(Duration::from_secs(300)))
    }
}

/// Current execution or waiting activity of a hosted session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityState {
    /// No prompt turn is running and no prompts are pending.
    #[default]
    Idle,
    /// A prompt turn is actively executing.
    Running,
    /// Waiting on a pending tool permission approval.
    WaitingPermission,
    /// Waiting on a pending user elicitation prompt.
    WaitingElicitation,
}

impl SessionActivityState {
    /// Returns the wire string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::WaitingElicitation => "waiting_elicitation",
        }
    }
}

struct AttachedClient {
    mode: AttachMode,
    writer: OutboundWriter,
    caps: AcpClientCapabilities,
}

struct PendingPermissionEntry {
    pending: PendingAcpPermission,
    offered_options: &'static [PermissionOption],
    request: RpcRequest,
    delivered_to: HashSet<ClientId>,
    session_scoped: bool,
    timeout_task: Option<JoinHandle<()>>,
}

impl PendingPermissionEntry {
    fn cancel_timeout(&mut self) {
        if let Some(handle) = self.timeout_task.take() {
            handle.abort();
        }
    }
}

struct PendingElicitationEntry {
    mode: ElicitationKind,
    request: RpcRequest,
    delivered_to: HashSet<ClientId>,
    reply_tx: oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>,
    timeout_task: Option<JoinHandle<()>>,
}

impl PendingElicitationEntry {
    fn cancel_timeout(&mut self) {
        if let Some(handle) = self.timeout_task.take() {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElicitationKind {
    Form,
    Url,
}

struct RouterState {
    clients: HashMap<ClientId, AttachedClient>,
    pending_permissions: HashMap<String, PendingPermissionEntry>,
    pending_elicitations: HashMap<String, PendingElicitationEntry>,
}

/// Per-session router arbitrating `session/request_permission` and `elicitation/create` across
/// zero, one, or many attached clients.
pub struct AttachedClientRouter {
    session_id: String,
    detached_policy: DetachedPermissionPolicy,
    emit_cancel_on_deny: bool,
    drop_on_full: bool,
    perm_id_counter: Arc<AtomicU64>,
    elicit_id_counter: Arc<AtomicU64>,
    state: Mutex<RouterState>,
}

impl AttachedClientRouter {
    /// Creates a new per-session client router sharing host-wide request ID counters.
    pub fn new(
        session_id: String,
        detached_policy: DetachedPermissionPolicy,
        perm_id_counter: Arc<AtomicU64>,
        elicit_id_counter: Arc<AtomicU64>,
    ) -> Self {
        Self {
            session_id,
            detached_policy,
            emit_cancel_on_deny: true,
            drop_on_full: true,
            perm_id_counter,
            elicit_id_counter,
            state: Mutex::new(RouterState {
                clients: HashMap::new(),
                pending_permissions: HashMap::new(),
                pending_elicitations: HashMap::new(),
            }),
        }
    }

    /// Configures whether denying pending permissions emits `$/cancel_request` notifications.
    #[must_use]
    pub const fn with_cancel_on_deny(mut self, emit: bool) -> Self {
        self.emit_cancel_on_deny = emit;
        self
    }

    /// Configures whether full outbound channels are evicted immediately (multi-client mode)
    /// rather than awaiting capacity (single-connection stdio mode).
    #[must_use]
    pub const fn with_drop_on_full(mut self, drop_on_full: bool) -> Self {
        self.drop_on_full = drop_on_full;
        self
    }

    /// Returns the number of currently attached clients (interactive and observer).
    pub fn attached_client_count(&self) -> usize {
        lock_unpoisoned(&self.state).clients.len()
    }

    /// Returns the union of `session.{compaction,notices,team}` capabilities across all attached
    /// non-closed clients, or `None` when no live clients are attached.
    pub fn attached_session_capabilities(&self) -> Option<ClientSessionCapabilities> {
        let guard = lock_unpoisoned(&self.state);
        let mut any = false;
        let mut caps = ClientSessionCapabilities::default();
        for client in guard.clients.values() {
            if client.writer.is_closed() {
                continue;
            }
            any = true;
            caps.compaction |= client.caps.session.compaction;
            caps.notices |= client.caps.session.notices;
            caps.team |= client.caps.session.team;
        }
        any.then_some(caps)
    }

    /// Returns `true` if any attached interactive client advertises `elicitation.form`.
    pub fn supports_elicitation_form(&self) -> bool {
        lock_unpoisoned(&self.state)
            .clients
            .values()
            .any(|c| c.mode == AttachMode::Interactive && c.caps.elicitation.form)
    }

    /// Returns `true` if any attached interactive client advertises `elicitation.url`.
    pub fn supports_elicitation_url(&self) -> bool {
        lock_unpoisoned(&self.state)
            .clients
            .values()
            .any(|c| c.mode == AttachMode::Interactive && c.caps.elicitation.url)
    }

    /// Returns `WaitingPermission` or `WaitingElicitation` when the session has pending prompts.
    pub fn waiting_state(&self) -> Option<SessionActivityState> {
        let guard = lock_unpoisoned(&self.state);
        if !guard.pending_permissions.is_empty() {
            Some(SessionActivityState::WaitingPermission)
        } else if !guard.pending_elicitations.is_empty() {
            Some(SessionActivityState::WaitingElicitation)
        } else {
            None
        }
    }

    /// Synchronously registers an initial client before any prompts exist.
    #[cfg(test)]
    pub(crate) fn attach_initial(
        &self,
        client_id: ClientId,
        mode: AttachMode,
        writer: OutboundWriter,
        caps: AcpClientCapabilities,
    ) {
        lock_unpoisoned(&self.state)
            .clients
            .insert(client_id, AttachedClient { mode, writer, caps });
    }

    /// Attaches `client_id` to this session.
    ///
    /// When `mode == AttachMode::Interactive`, any currently parked or pending permission and
    /// elicitation prompts are immediately sent to the newly attached client and parked timeout
    /// timers are cancelled. When downgrading an existing interactive client to
    /// [`AttachMode::Observer`] (or dropping an elicitation capability), pending prompts already
    /// delivered to `client_id` are cancelled on that client and detached-client policies run if
    /// no interactive or capable client remains.
    pub async fn attach(
        self: &Arc<Self>,
        client_id: ClientId,
        mode: AttachMode,
        writer: OutboundWriter,
        caps: AcpClientCapabilities,
    ) {
        let (pending_to_send, cancel_on_client, denied_perms, cancelled_elicits) = {
            let mut guard = lock_unpoisoned(&self.state);
            let previous_writer = guard
                .clients
                .insert(
                    client_id,
                    AttachedClient {
                        mode,
                        writer: writer.clone(),
                        caps,
                    },
                )
                .map(|old| old.writer);

            let mut to_send = Vec::new();
            let mut cancel_ids = Vec::new();
            if mode == AttachMode::Interactive {
                for entry in guard.pending_permissions.values_mut() {
                    entry.cancel_timeout();
                    if entry.delivered_to.insert(client_id) {
                        to_send.push(entry.request.clone());
                    }
                }
                for (req_id, entry) in &mut guard.pending_elicitations {
                    let capable = match entry.mode {
                        ElicitationKind::Form => caps.elicitation.form,
                        ElicitationKind::Url => caps.elicitation.url,
                    };
                    if capable {
                        entry.cancel_timeout();
                        if entry.delivered_to.insert(client_id) {
                            to_send.push(entry.request.clone());
                        }
                    } else if entry.delivered_to.remove(&client_id) {
                        cancel_ids.push(req_id.clone());
                    }
                }
            } else {
                for (req_id, entry) in &mut guard.pending_permissions {
                    if entry.delivered_to.remove(&client_id) {
                        cancel_ids.push(req_id.clone());
                    }
                }
                for (req_id, entry) in &mut guard.pending_elicitations {
                    if entry.delivered_to.remove(&client_id) {
                        cancel_ids.push(req_id.clone());
                    }
                }
            }

            let (denied_perms, cancelled_elicits) = if cancel_ids.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                self.apply_detached_policy_transitions(&mut guard)
            };
            let cancel_writer = previous_writer.unwrap_or_else(|| writer.clone());
            (
                to_send,
                (cancel_ids, cancel_writer),
                denied_perms,
                cancelled_elicits,
            )
        };

        let (cancel_ids, cancel_writer) = cancel_on_client;
        for req_id in cancel_ids {
            send_cancel_notifications(
                &req_id,
                std::slice::from_ref(&cancel_writer),
                self.drop_on_full,
            )
            .await;
        }
        for pending in denied_perms {
            pending.respond(PermissionDecision::Deny);
        }
        for tx in cancelled_elicits {
            _ = tx.send(Err(ElicitationError::Cancelled));
        }
        for req in pending_to_send {
            _ = writer.send_request(&req).await;
        }
    }

    /// Detaches `client_id` from this session.
    ///
    /// If zero interactive clients remain and there are pending prompts, either denies or cancels
    /// them immediately (`DetachedPermissionPolicy::Deny`) or starts park timeout timers
    /// (`DetachedPermissionPolicy::ParkWithTimeout`).
    pub fn detach(self: &Arc<Self>, client_id: ClientId) {
        let (denied_perms, cancelled_elicits) = {
            let mut guard = lock_unpoisoned(&self.state);
            remove_clients(&mut guard, &[client_id]);
            self.apply_detached_policy_transitions(&mut guard)
        };

        resolve_detached_transitions(denied_perms, cancelled_elicits);
    }

    fn apply_detached_policy_transitions(
        self: &Arc<Self>,
        guard: &mut RouterState,
    ) -> (
        Vec<PendingAcpPermission>,
        Vec<oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>>,
    ) {
        let has_interactive = guard
            .clients
            .values()
            .any(|c| c.mode == AttachMode::Interactive && !c.writer.is_closed());
        let has_form_client = guard.clients.values().any(|c| {
            c.mode == AttachMode::Interactive && !c.writer.is_closed() && c.caps.elicitation.form
        });
        let has_url_client = guard.clients.values().any(|c| {
            c.mode == AttachMode::Interactive && !c.writer.is_closed() && c.caps.elicitation.url
        });

        let mut denied_perms = Vec::new();
        let mut cancelled_elicits = Vec::new();

        if !has_interactive {
            match self.detached_policy {
                DetachedPermissionPolicy::Deny => {
                    for (_, mut entry) in guard.pending_permissions.drain() {
                        entry.cancel_timeout();
                        denied_perms.push(entry.pending);
                    }
                }
                DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                    if let Some(dur) = timeout.filter(|d| !d.is_zero()) {
                        for (req_id, entry) in &mut guard.pending_permissions {
                            if entry.timeout_task.is_none() {
                                entry.timeout_task = Some(spawn_permission_timeout(
                                    Arc::clone(self),
                                    req_id.clone(),
                                    dur,
                                ));
                            }
                        }
                    }
                }
            }
        }

        let mut elicit_ids_to_cancel = Vec::new();
        for (req_id, entry) in &mut guard.pending_elicitations {
            let has_capable = match entry.mode {
                ElicitationKind::Form => has_form_client,
                ElicitationKind::Url => has_url_client,
            };
            if !has_capable {
                match self.detached_policy {
                    DetachedPermissionPolicy::Deny => {
                        elicit_ids_to_cancel.push(req_id.clone());
                    }
                    DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                        if let Some(dur) = timeout.filter(|d| !d.is_zero())
                            && entry.timeout_task.is_none()
                        {
                            entry.timeout_task = Some(spawn_elicitation_timeout(
                                Arc::clone(self),
                                req_id.clone(),
                                dur,
                            ));
                        }
                    }
                }
            }
        }
        for req_id in elicit_ids_to_cancel {
            if let Some(mut entry) = guard.pending_elicitations.remove(&req_id) {
                entry.cancel_timeout();
                cancelled_elicits.push(entry.reply_tx);
            }
        }

        (denied_perms, cancelled_elicits)
    }

    /// Broadcasts a tool permission request to all attached interactive clients, or parks or
    /// denies according to [`DetachedPermissionPolicy`] when zero interactive clients are
    /// attached.
    ///
    /// Returns `Ok(Some(req_id))` when the request is registered and awaiting a response,
    /// `Ok(None)` when resolved immediately (cancelled, cached, or denied while detached), or
    /// `Err(())` when all single-connection writers are closed in `Deny` mode.
    pub async fn request_permission(
        self: &Arc<Self>,
        pending: PendingAcpPermission,
        workdir: &Path,
        session_scoped: bool,
    ) -> Result<Option<String>, ()> {
        if pending.is_cancelled() {
            return Ok(None);
        }
        if let Some(cached) = pending.lookup_cached() {
            pending.respond(cached);
            return Ok(None);
        }

        let title = format_tool_title(&pending.tool_name, pending.summary.as_deref());
        let kind = classify_tool_kind(&pending.tool_name, pending.read_only);
        let locations = extract_tool_locations(&pending.arguments, workdir);
        let offered_options =
            permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
        let explicit_tool_call_id = pending.tool_call_id.clone();
        let arguments = pending.arguments.clone();
        let reason = pending
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let id_num = self.perm_id_counter.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("{PERMISSION_RPC_ID_PREFIX}{id_num}");
        let tool_call_id = explicit_tool_call_id.unwrap_or_else(|| req_id.clone());

        let mut tool_call = json!({
            "toolCallId": tool_call_id,
            "title": title,
            "kind": kind,
            "status": "pending",
            "rawInput": arguments,
        });
        if !locations.is_empty() {
            tool_call["locations"] = Value::Array(locations);
        }
        if let Some(reason) = reason {
            tool_call["content"] = json!([{
                "type": "content",
                "content": { "type": "text", "text": reason },
            }]);
        }

        let rpc_req = RpcRequest::new(
            req_id.clone(),
            "session/request_permission",
            json!({
                "sessionId": self.session_id,
                "toolCall": tool_call,
                "options": offered_options,
            }),
        );

        let targets: Vec<(ClientId, OutboundWriter)> = {
            let mut guard = lock_unpoisoned(&self.state);
            let interactive: Vec<(ClientId, OutboundWriter)> = guard
                .clients
                .iter()
                .filter(|(_, c)| c.mode == AttachMode::Interactive && !c.writer.is_closed())
                .map(|(&id, c)| (id, c.writer.clone()))
                .collect();

            if interactive.is_empty() {
                match self.detached_policy {
                    DetachedPermissionPolicy::Deny => {
                        drop(guard);
                        pending.respond(PermissionDecision::Deny);
                        return Err(());
                    }
                    DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                        let timeout_task = timeout.filter(|d| !d.is_zero()).map(|dur| {
                            spawn_permission_timeout(Arc::clone(self), req_id.clone(), dur)
                        });
                        guard.pending_permissions.insert(
                            req_id.clone(),
                            PendingPermissionEntry {
                                pending,
                                offered_options,
                                request: rpc_req,
                                delivered_to: HashSet::new(),
                                session_scoped,
                                timeout_task,
                            },
                        );
                        return Ok(Some(req_id));
                    }
                }
            }

            let delivered_to: HashSet<ClientId> = interactive.iter().map(|(id, _)| *id).collect();
            guard.pending_permissions.insert(
                req_id.clone(),
                PendingPermissionEntry {
                    pending,
                    offered_options,
                    request: rpc_req.clone(),
                    delivered_to,
                    session_scoped,
                    timeout_task: None,
                },
            );
            interactive
        };

        self.broadcast_permission_request(req_id, rpc_req, targets)
            .await
    }

    async fn broadcast_permission_request(
        self: &Arc<Self>,
        req_id: String,
        rpc_req: RpcRequest,
        targets: Vec<(ClientId, OutboundWriter)>,
    ) -> Result<Option<String>, ()> {
        let (any_written, failed_clients, evicted_clients) =
            broadcast_to_targets(&rpc_req, targets, self.drop_on_full).await;
        let (denied_perms, cancelled_elicits, denied_by_transition, should_deny) = {
            let mut guard = lock_unpoisoned(&self.state);
            let was_present = guard.pending_permissions.contains_key(&req_id);
            let (denied_perms, cancelled_elicits) = if evicted_clients.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                remove_clients(&mut guard, &evicted_clients);
                self.apply_detached_policy_transitions(&mut guard)
            };
            if let Some(entry) = guard.pending_permissions.get_mut(&req_id) {
                for cid in failed_clients {
                    entry.delivered_to.remove(&cid);
                }
                let should_deny = !any_written
                    && resolve_detached_after_broadcast(
                        self.detached_policy,
                        &entry.delivered_to,
                        &mut entry.timeout_task,
                        |dur| spawn_permission_timeout(Arc::clone(self), req_id.clone(), dur),
                    );
                (denied_perms, cancelled_elicits, false, should_deny)
            } else {
                let denied_by_transition = was_present && !denied_perms.is_empty();
                (denied_perms, cancelled_elicits, denied_by_transition, false)
            }
        };
        resolve_detached_transitions(denied_perms, cancelled_elicits);
        if denied_by_transition {
            return Err(());
        }
        if should_deny {
            self.deny_permission(&req_id).await;
            return Err(());
        }
        Ok(Some(req_id))
    }

    /// Resolves a pending permission from `responding_client` if still open, sending
    /// `$/cancel_request` to all other interactive clients that received the prompt.
    ///
    /// Returns `true` if `resp.id` matched a pending permission on this router.
    pub async fn resolve_permission_response(
        &self,
        responding_client: ClientId,
        resp: &RpcResponse,
    ) -> bool {
        let Some(id_str) = resp.id.as_str() else {
            return false;
        };

        let (entry, cancel_targets) = {
            let mut guard = lock_unpoisoned(&self.state);
            let is_interactive = guard
                .clients
                .get(&responding_client)
                .is_some_and(|c| c.mode == AttachMode::Interactive);
            let was_delivered = guard
                .pending_permissions
                .get(id_str)
                .is_some_and(|e| e.delivered_to.contains(&responding_client));
            if !is_interactive || !was_delivered {
                return false;
            }
            let Some(mut entry) = guard.pending_permissions.remove(id_str) else {
                return false;
            };
            entry.cancel_timeout();
            let cancel_targets: Vec<OutboundWriter> = entry
                .delivered_to
                .iter()
                .filter(|&&cid| cid != responding_client)
                .filter_map(|cid| guard.clients.get(cid).map(|c| c.writer.clone()))
                .collect();
            (entry, cancel_targets)
        };

        let (decision, scope) = parse_permission_decision(resp, |option_id| {
            entry
                .offered_options
                .iter()
                .any(|opt| opt.id() == option_id)
        });
        if scope == PermissionDecisionScope::Session {
            entry.pending.record_session_decision(decision);
        }
        entry.pending.respond(decision);

        send_cancel_notifications(id_str, &cancel_targets, self.drop_on_full).await;
        true
    }

    /// Denies a specific pending permission and dismisses it on interactive clients when enabled.
    pub async fn deny_permission(&self, req_id: &str) {
        let (entry, cancel_targets) = {
            let mut guard = lock_unpoisoned(&self.state);
            let Some(mut entry) = guard.pending_permissions.remove(req_id) else {
                return;
            };
            entry.cancel_timeout();
            let cancel_targets = if self.emit_cancel_on_deny {
                collect_delivered_writers(&guard, &entry.delivered_to)
            } else {
                Vec::new()
            };
            (entry, cancel_targets)
        };
        entry.pending.respond(PermissionDecision::Deny);
        if !cancel_targets.is_empty() {
            send_cancel_notifications(req_id, &cancel_targets, self.drop_on_full).await;
        }
    }

    /// Denies all pending permissions registered on this session.
    pub async fn deny_all_permissions(&self) {
        self.deny_matching_permissions(|_| true).await;
    }

    /// Denies only session-scoped pending permissions (used by `session/cancel` and cleanup).
    pub async fn deny_session_scoped_permissions(&self) {
        self.deny_matching_permissions(|entry| entry.session_scoped)
            .await;
    }

    async fn deny_matching_permissions(&self, predicate: impl Fn(&PendingPermissionEntry) -> bool) {
        let to_deny: Vec<(String, PendingPermissionEntry, Vec<OutboundWriter>)> = {
            let mut guard = lock_unpoisoned(&self.state);
            let ids: Vec<String> = guard
                .pending_permissions
                .iter()
                .filter(|(_, entry)| predicate(entry))
                .map(|(id, _)| id.clone())
                .collect();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(mut entry) = guard.pending_permissions.remove(&id) {
                    entry.cancel_timeout();
                    let cancel_targets = if self.emit_cancel_on_deny {
                        collect_delivered_writers(&guard, &entry.delivered_to)
                    } else {
                        Vec::new()
                    };
                    out.push((id, entry, cancel_targets));
                }
            }
            out
        };
        for (id, entry, cancel_targets) in to_deny {
            entry.pending.respond(PermissionDecision::Deny);
            if !cancel_targets.is_empty() {
                send_cancel_notifications(&id, &cancel_targets, self.drop_on_full).await;
            }
        }
    }

    /// Broadcasts an `elicitation/create` request to all attached interactive clients supporting
    /// the requested mode, parking with timeout or cancelling if detached.
    pub async fn request_elicitation(
        self: &Arc<Self>,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        if cancel.is_cancelled() {
            return Err(ElicitationError::Cancelled);
        }

        let (kind, params) = match request.mode {
            ElicitationMode::Form { requested_schema } => {
                validate_form_schema(&requested_schema)?;
                (
                    ElicitationKind::Form,
                    json!({
                        "sessionId": self.session_id,
                        "mode": "form",
                        "message": request.message,
                        "requestedSchema": requested_schema,
                    }),
                )
            }
            ElicitationMode::Url {
                url,
                elicitation_id,
            } => (
                ElicitationKind::Url,
                json!({
                    "sessionId": self.session_id,
                    "mode": "url",
                    "message": request.message,
                    "url": url,
                    "elicitationId": elicitation_id,
                }),
            ),
        };

        let id_num = self.elicit_id_counter.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("{ELICITATION_RPC_ID_PREFIX}{id_num}");
        let rpc_req = RpcRequest::new(req_id.clone(), "elicitation/create", params);
        let (reply_tx, mut reply_rx) = oneshot::channel();

        let targets = self.register_elicitation(&req_id, kind, &rpc_req, reply_tx)?;
        if !self
            .broadcast_elicitation_targets(&req_id, &rpc_req, targets)
            .await
        {
            return Err(ElicitationError::Cancelled);
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.cancel_elicitation(&req_id).await;
                Err(ElicitationError::Cancelled)
            }
            res = &mut reply_rx => res.unwrap_or(Err(ElicitationError::Cancelled)),
        }
    }

    fn register_elicitation(
        self: &Arc<Self>,
        req_id: &str,
        kind: ElicitationKind,
        rpc_req: &RpcRequest,
        reply_tx: oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>,
    ) -> Result<Vec<(ClientId, OutboundWriter)>, ElicitationError> {
        let mut guard = lock_unpoisoned(&self.state);
        let capable: Vec<(ClientId, OutboundWriter)> = guard
            .clients
            .iter()
            .filter(|(_, c)| {
                c.mode == AttachMode::Interactive
                    && !c.writer.is_closed()
                    && match kind {
                        ElicitationKind::Form => c.caps.elicitation.form,
                        ElicitationKind::Url => c.caps.elicitation.url,
                    }
            })
            .map(|(&id, c)| (id, c.writer.clone()))
            .collect();

        if capable.is_empty() {
            match self.detached_policy {
                DetachedPermissionPolicy::Deny => Err(ElicitationError::Cancelled),
                DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                    let timeout_task = timeout.filter(|d| !d.is_zero()).map(|dur| {
                        spawn_elicitation_timeout(Arc::clone(self), req_id.to_owned(), dur)
                    });
                    guard.pending_elicitations.insert(
                        req_id.to_owned(),
                        PendingElicitationEntry {
                            mode: kind,
                            request: rpc_req.clone(),
                            delivered_to: HashSet::new(),
                            reply_tx,
                            timeout_task,
                        },
                    );
                    Ok(Vec::new())
                }
            }
        } else {
            let delivered_to: HashSet<ClientId> = capable.iter().map(|(id, _)| *id).collect();
            guard.pending_elicitations.insert(
                req_id.to_owned(),
                PendingElicitationEntry {
                    mode: kind,
                    request: rpc_req.clone(),
                    delivered_to,
                    reply_tx,
                    timeout_task: None,
                },
            );
            Ok(capable)
        }
    }

    async fn broadcast_elicitation_targets(
        self: &Arc<Self>,
        req_id: &str,
        rpc_req: &RpcRequest,
        targets: Vec<(ClientId, OutboundWriter)>,
    ) -> bool {
        if targets.is_empty() {
            return true;
        }
        let (any_written, failed_clients, evicted_clients) =
            broadcast_to_targets(rpc_req, targets, self.drop_on_full).await;
        let (denied_perms, cancelled_elicits, cancelled_by_transition, should_cancel) = {
            let mut guard = lock_unpoisoned(&self.state);
            let was_present = guard.pending_elicitations.contains_key(req_id);
            let (denied_perms, cancelled_elicits) = if evicted_clients.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                remove_clients(&mut guard, &evicted_clients);
                self.apply_detached_policy_transitions(&mut guard)
            };
            if let Some(entry) = guard.pending_elicitations.get_mut(req_id) {
                for cid in failed_clients {
                    entry.delivered_to.remove(&cid);
                }
                let should_cancel = !any_written
                    && resolve_detached_after_broadcast(
                        self.detached_policy,
                        &entry.delivered_to,
                        &mut entry.timeout_task,
                        |dur| spawn_elicitation_timeout(Arc::clone(self), req_id.to_owned(), dur),
                    );
                (denied_perms, cancelled_elicits, false, should_cancel)
            } else {
                let cancelled_by_transition = was_present && !cancelled_elicits.is_empty();
                (
                    denied_perms,
                    cancelled_elicits,
                    cancelled_by_transition,
                    false,
                )
            }
        };
        resolve_detached_transitions(denied_perms, cancelled_elicits);
        if cancelled_by_transition {
            return false;
        }
        if should_cancel {
            self.cancel_elicitation(req_id).await;
            return false;
        }
        true
    }

    /// Resolves a pending elicitation from `responding_client`, sending `$/cancel_request` to all
    /// other interactive clients that received it.
    pub async fn resolve_elicitation_response(
        &self,
        responding_client: ClientId,
        resp: &RpcResponse,
    ) -> bool {
        let Some(id_str) = resp.id.as_str() else {
            return false;
        };

        let (entry, cancel_targets) = {
            let mut guard = lock_unpoisoned(&self.state);
            let is_interactive = guard
                .clients
                .get(&responding_client)
                .is_some_and(|c| c.mode == AttachMode::Interactive);
            let was_delivered = guard
                .pending_elicitations
                .get(id_str)
                .is_some_and(|e| e.delivered_to.contains(&responding_client));
            if !is_interactive || !was_delivered {
                return false;
            }
            let Some(mut entry) = guard.pending_elicitations.remove(id_str) else {
                return false;
            };
            entry.cancel_timeout();
            let cancel_targets: Vec<OutboundWriter> = entry
                .delivered_to
                .iter()
                .filter(|&&cid| cid != responding_client)
                .filter_map(|cid| guard.clients.get(cid).map(|c| c.writer.clone()))
                .collect();
            (entry, cancel_targets)
        };

        let outcome = match &resp.error {
            Some(err) => Err(ElicitationError::Rejected(err.message.clone())),
            None => parse_elicitation_outcome(resp.result.as_ref().unwrap_or(&Value::Null)),
        };
        _ = entry.reply_tx.send(outcome);

        send_cancel_notifications(id_str, &cancel_targets, self.drop_on_full).await;
        true
    }

    /// Cancels a pending elicitation and dismisses it on all interactive clients.
    pub async fn cancel_elicitation(&self, req_id: &str) {
        let (entry, cancel_targets) = {
            let mut guard = lock_unpoisoned(&self.state);
            let Some(mut entry) = guard.pending_elicitations.remove(req_id) else {
                return;
            };
            entry.cancel_timeout();
            let cancel_targets = collect_delivered_writers(&guard, &entry.delivered_to);
            (entry, cancel_targets)
        };
        _ = entry.reply_tx.send(Err(ElicitationError::Cancelled));
        send_cancel_notifications(req_id, &cancel_targets, self.drop_on_full).await;
    }

    /// Cancels all pending elicitations on this session.
    pub async fn cancel_all_elicitations(&self) {
        let to_cancel: Vec<(String, PendingElicitationEntry, Vec<OutboundWriter>)> = {
            let mut guard = lock_unpoisoned(&self.state);
            let ids: Vec<String> = guard.pending_elicitations.keys().cloned().collect();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(mut entry) = guard.pending_elicitations.remove(&id) {
                    entry.cancel_timeout();
                    let cancel_targets = collect_delivered_writers(&guard, &entry.delivered_to);
                    out.push((id, entry, cancel_targets));
                }
            }
            out
        };
        for (id, entry, targets) in to_cancel {
            _ = entry.reply_tx.send(Err(ElicitationError::Cancelled));
            send_cancel_notifications(&id, &targets, self.drop_on_full).await;
        }
    }
}

/// [`ElicitationHandler`] backed by an [`AttachedClientRouter`].
pub struct SessionElicitationHandler {
    router: Arc<AttachedClientRouter>,
    always_advertise_form: bool,
    always_advertise_url: bool,
}

impl SessionElicitationHandler {
    /// Creates a new router-backed elicitation handler.
    pub const fn new(
        router: Arc<AttachedClientRouter>,
        always_advertise_form: bool,
        always_advertise_url: bool,
    ) -> Self {
        Self {
            router,
            always_advertise_form,
            always_advertise_url,
        }
    }
}

#[async_trait]
impl ElicitationHandler for SessionElicitationHandler {
    fn supports_form(&self) -> bool {
        self.always_advertise_form || self.router.supports_elicitation_form()
    }

    fn supports_url(&self) -> bool {
        self.always_advertise_url || self.router.supports_elicitation_url()
    }

    async fn elicit(
        &self,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        match &request.mode {
            ElicitationMode::Form { .. } if !self.supports_form() => {
                return Err(ElicitationError::UnsupportedMode("form"));
            }
            ElicitationMode::Url { .. } if !self.supports_url() => {
                return Err(ElicitationError::UnsupportedMode("url"));
            }
            _ => {}
        }
        self.router.request_elicitation(request, cancel).await
    }
}

async fn broadcast_to_targets(
    rpc_req: &RpcRequest,
    targets: Vec<(ClientId, OutboundWriter)>,
    drop_on_full: bool,
) -> (bool, Vec<ClientId>, Vec<ClientId>) {
    let Ok(line) = serde_json::to_string(rpc_req) else {
        let failed = targets.into_iter().map(|(cid, _)| cid).collect();
        return (false, failed, Vec::new());
    };
    let mut any_written = false;
    let mut failed_clients = Vec::new();
    let mut evicted_clients = Vec::new();
    for (cid, writer) in targets {
        if drop_on_full {
            match writer.try_send_line(line.clone()) {
                TrySendStatus::Sent => any_written = true,
                TrySendStatus::Full => {
                    failed_clients.push(cid);
                    evicted_clients.push(cid);
                }
                TrySendStatus::Closed => failed_clients.push(cid),
            }
        } else {
            match writer.send_raw_line(line.clone()).await {
                WriteStatus::Written => any_written = true,
                WriteStatus::Closed => failed_clients.push(cid),
            }
        }
    }
    (any_written, failed_clients, evicted_clients)
}

fn remove_clients(guard: &mut RouterState, client_ids: &[ClientId]) {
    for &cid in client_ids {
        guard.clients.remove(&cid);
        for entry in guard.pending_permissions.values_mut() {
            entry.delivered_to.remove(&cid);
        }
        for entry in guard.pending_elicitations.values_mut() {
            entry.delivered_to.remove(&cid);
        }
    }
}

fn resolve_detached_transitions(
    denied_perms: Vec<PendingAcpPermission>,
    cancelled_elicits: Vec<oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>>,
) {
    for pending in denied_perms {
        pending.respond(PermissionDecision::Deny);
    }
    for tx in cancelled_elicits {
        _ = tx.send(Err(ElicitationError::Cancelled));
    }
}

fn resolve_detached_after_broadcast(
    policy: DetachedPermissionPolicy,
    delivered_to: &HashSet<ClientId>,
    timeout_task: &mut Option<JoinHandle<()>>,
    spawn_timeout: impl FnOnce(Duration) -> JoinHandle<()>,
) -> bool {
    if !delivered_to.is_empty() {
        return false;
    }
    match policy {
        DetachedPermissionPolicy::Deny => true,
        DetachedPermissionPolicy::ParkWithTimeout(Some(dur)) if !dur.is_zero() => {
            if timeout_task.is_none() {
                *timeout_task = Some(spawn_timeout(dur));
            }
            false
        }
        DetachedPermissionPolicy::ParkWithTimeout(_) => false,
    }
}

fn collect_delivered_writers(
    guard: &RouterState,
    delivered_to: &HashSet<ClientId>,
) -> Vec<OutboundWriter> {
    delivered_to
        .iter()
        .filter_map(|cid| guard.clients.get(cid).map(|c| c.writer.clone()))
        .collect()
}

fn spawn_permission_timeout(
    router: Arc<AttachedClientRouter>,
    req_id: String,
    timeout: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        router.deny_permission(&req_id).await;
    })
}

fn spawn_elicitation_timeout(
    router: Arc<AttachedClientRouter>,
    req_id: String,
    timeout: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        router.cancel_elicitation(&req_id).await;
    })
}

async fn send_cancel_notifications(req_id: &str, writers: &[OutboundWriter], drop_on_full: bool) {
    if writers.is_empty() {
        return;
    }
    let notification =
        RpcNotification::new(ACP_CANCEL_REQUEST_METHOD, json!({ "requestId": req_id }));
    let Ok(line) = serde_json::to_string(&notification) else {
        return;
    };
    for writer in writers {
        if writer.is_closed() {
            continue;
        }
        if drop_on_full {
            _ = writer.try_send_line(line.clone());
        } else {
            _ = writer.send_raw_line(line.clone()).await;
        }
    }
}

pub(crate) fn parse_permission_decision(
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

fn parse_elicitation_outcome(value: &Value) -> Result<ElicitationOutcome, ElicitationError> {
    let Some(obj) = value.as_object() else {
        return Err(ElicitationError::Transport(
            "elicitation/create response must be a JSON object".to_owned(),
        ));
    };

    let Some(action) = obj.get("action").and_then(Value::as_str) else {
        return Err(ElicitationError::Transport(
            "elicitation/create response missing string `action`".to_owned(),
        ));
    };

    match action {
        "accept" => {
            let content = match obj.get("content") {
                None | Some(Value::Null) => None,
                Some(Value::Object(map)) => {
                    let mut out = BTreeMap::new();
                    for (k, v) in map {
                        out.insert(k.clone(), v.clone());
                    }
                    Some(out)
                }
                Some(_) => {
                    return Err(ElicitationError::Transport(
                        "elicitation/create response `content` must be a JSON object".to_owned(),
                    ));
                }
            };
            Ok(ElicitationOutcome::Accept { content })
        }
        "decline" => Ok(ElicitationOutcome::Decline),
        "cancel" => Ok(ElicitationOutcome::Cancel),
        other => Err(ElicitationError::Transport(format!(
            "unexpected elicitation/create action `{other}`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use ox_core::agent::{CancellationToken, PermissionHandler as _, PermissionRequest};
    use ox_core::elicitation::{
        ElicitationError, ElicitationMode, ElicitationOutcome, ElicitationRequest,
    };
    use ox_core::hooks::PermissionDecision;
    use ox_core::permissions::PermissionDecisionScope;
    use ox_jsonrpc::{Response as RpcResponse, RpcError};
    use serde_json::{Value, json};

    use super::{
        AttachMode, AttachedClientRouter, DetachedPermissionPolicy, SessionActivityState,
        parse_elicitation_outcome, parse_permission_decision,
    };
    use crate::ACP_CANCEL_REQUEST_METHOD;
    use crate::permissions::permission_channel;
    use crate::server::protocol::{AcpClientCapabilities, ClientElicitationCapabilities};
    use crate::session_worker::ClientSessionCapabilities;
    use crate::writer::OutboundWriter;

    fn new_router(policy: DetachedPermissionPolicy) -> Arc<AttachedClientRouter> {
        Arc::new(AttachedClientRouter::new(
            "session-1".to_owned(),
            policy,
            Arc::new(AtomicU64::new(1)),
            Arc::new(AtomicU64::new(1)),
        ))
    }

    #[tokio::test]
    async fn permission_broadcasts_to_interactive_skips_observer_and_cancels_loser() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        let (w_obs, mut rx_obs, _c_obs) = OutboundWriter::channel();

        router
            .attach(
                1,
                AttachMode::Interactive,
                w1,
                AcpClientCapabilities::default(),
            )
            .await;
        router
            .attach(
                2,
                AttachMode::Interactive,
                w2,
                AcpClientCapabilities::default(),
            )
            .await;
        router
            .attach(
                3,
                AttachMode::Observer,
                w_obs,
                AcpClientCapabilities::default(),
            )
            .await;

        let (handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            let args = json!({ "command": "echo hi" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        });

        let pending = perm_rx.recv().await.expect("pending perm");
        let req_id = router
            .request_permission(pending, Path::new("/tmp"), false)
            .await
            .expect("ok")
            .expect("req_id");
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingPermission)
        );

        // Both interactive clients received the request and the observer received nothing.
        let f1: Value = serde_json::from_str(&rx1.recv().await.expect("c1 req")).expect("json");
        let f2: Value = serde_json::from_str(&rx2.recv().await.expect("c2 req")).expect("json");
        assert_eq!(f1["method"], "session/request_permission");
        assert_eq!(f2["method"], "session/request_permission");
        assert_eq!(f1["id"], req_id);
        assert!(
            rx_obs.try_recv().is_err(),
            "observer must not receive permission prompts"
        );

        // Client 1 responds first -> resolves Allow and cancels on Client 2.
        let resp = RpcResponse::ok(
            json!(req_id),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
        );
        assert!(router.resolve_permission_response(1, &resp).await);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
        assert_eq!(router.waiting_state(), None);

        let cancel: Value =
            serde_json::from_str(&rx2.recv().await.expect("c2 cancel")).expect("json");
        assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(cancel["params"]["requestId"], req_id);
    }

    #[tokio::test(start_paused = true)]
    async fn detached_permission_parks_and_delivers_on_attach_or_denies_on_timeout() {
        let router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
            Duration::from_secs(10),
        )));

        // Case 1: parked permission delivered when interactive client attaches.
        let (handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            let args = json!({ "command": "ls" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        });
        let pending = perm_rx.recv().await.expect("pending");
        let req_id = router
            .request_permission(pending, Path::new("/tmp"), false)
            .await
            .expect("parked")
            .expect("req_id");
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingPermission)
        );

        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        router
            .attach(
                1,
                AttachMode::Interactive,
                w1,
                AcpClientCapabilities::default(),
            )
            .await;
        let delivered: Value =
            serde_json::from_str(&rx1.recv().await.expect("delivered")).expect("json");
        assert_eq!(delivered["id"], req_id);

        assert!(
            router
                .resolve_permission_response(
                    1,
                    &RpcResponse::ok(
                        json!(req_id),
                        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
                    ),
                )
                .await
        );
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);

        // Case 2: detach client, park another permission, let timeout expire -> fails closed Deny.
        router.detach(1);
        let (handler2, mut perm_rx2) = permission_channel();
        let check_task2 = tokio::spawn(async move {
            let args = json!({ "command": "rm -rf /" });
            handler2.check(&PermissionRequest::new("bash", &args)).await
        });
        let pending2 = perm_rx2.recv().await.expect("pending2");
        _ = router
            .request_permission(pending2, Path::new("/tmp"), false)
            .await
            .expect("parked2");
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingPermission)
        );

        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(check_task2.await.expect("join2"), PermissionDecision::Deny);
        assert_eq!(router.waiting_state(), None);
    }

    #[tokio::test]
    async fn elicitation_broadcasts_first_responder_wins_and_cancels_loser() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: true,
                url: false,
            },
            ..AcpClientCapabilities::default()
        };
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        router.attach(1, AttachMode::Interactive, w1, caps).await;
        router.attach(2, AttachMode::Interactive, w2, caps).await;

        let router_clone = Arc::clone(&router);
        let task = tokio::spawn(async move {
            router_clone
                .request_elicitation(
                    ElicitationRequest {
                        message: "Confirm?".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "ok": { "type": "boolean" } },
                                "required": ["ok"]
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });

        let f1: Value = serde_json::from_str(&rx1.recv().await.expect("c1")).expect("json");
        let f2: Value = serde_json::from_str(&rx2.recv().await.expect("c2")).expect("json");
        assert_eq!(f1["method"], "elicitation/create");
        assert_eq!(f1["id"], f2["id"]);
        let req_id = f1["id"].as_str().expect("id").to_owned();

        assert!(
            router
                .resolve_elicitation_response(
                    2,
                    &RpcResponse::ok(json!(req_id), json!({ "action": "decline" })),
                )
                .await
        );
        assert_eq!(task.await.expect("join"), Ok(ElicitationOutcome::Decline));

        let cancel: Value =
            serde_json::from_str(&rx1.recv().await.expect("c1 cancel")).expect("json");
        assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(cancel["params"]["requestId"], req_id);

        // Detached with Deny policy fails closed with Cancelled.
        router.detach(1);
        router.detach(2);
        let err = router
            .request_elicitation(
                ElicitationRequest {
                    message: "Detached?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "ok": { "type": "boolean" } },
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("detached deny");
        assert_eq!(err, ElicitationError::Cancelled);
    }

    #[tokio::test]
    async fn elicitation_parks_while_detached_delivers_on_attach_and_times_out() {
        tokio::time::pause();
        let router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
            Duration::from_secs(5),
        )));

        // Start a URL elicitation while detached -> parks in WaitingElicitation.
        let r1 = Arc::clone(&router);
        let t1 = tokio::spawn(async move {
            r1.request_elicitation(
                ElicitationRequest {
                    message: "Authorize URL".to_owned(),
                    mode: ElicitationMode::Url {
                        url: "https://example.com/auth".to_owned(),
                        elicitation_id: "elicit-1".to_owned(),
                    },
                },
                CancellationToken::new(),
            )
            .await
        });
        tokio::task::yield_now().await;
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingElicitation)
        );

        // Newly attaching interactive client with URL capability immediately receives it.
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let url_caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: false,
                url: true,
            },
            ..AcpClientCapabilities::default()
        };
        router
            .attach(1, AttachMode::Interactive, w1, url_caps)
            .await;
        let frame: Value =
            serde_json::from_str(&rx1.recv().await.expect("url frame")).expect("json");
        assert_eq!(frame["method"], "elicitation/create");
        let req_id = frame["id"].as_str().expect("id").to_owned();
        assert!(
            router
                .resolve_elicitation_response(
                    1,
                    &RpcResponse::ok(json!(req_id), json!({ "action": "accept" })),
                )
                .await
        );
        assert_eq!(
            t1.await.expect("join"),
            Ok(ElicitationOutcome::Accept { content: None })
        );

        // Second parked elicitation with no client attaching times out and cancels.
        router.detach(1);
        let r2 = Arc::clone(&router);
        let t2 = tokio::spawn(async move {
            r2.request_elicitation(
                ElicitationRequest {
                    message: "Will timeout".to_owned(),
                    mode: ElicitationMode::Url {
                        url: "https://example.com/timeout".to_owned(),
                        elicitation_id: "elicit-2".to_owned(),
                    },
                },
                CancellationToken::new(),
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(t2.await.expect("join2"), Err(ElicitationError::Cancelled));
        assert_eq!(router.waiting_state(), None);
    }

    #[tokio::test]
    async fn observer_and_unattached_clients_cannot_resolve_permissions_or_elicitations() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: true,
                url: false,
            },
            ..AcpClientCapabilities::default()
        };
        let (w_int, mut rx_int, _c1) = OutboundWriter::channel();
        let (w_obs, _rx_obs, _c2) = OutboundWriter::channel();
        router.attach(1, AttachMode::Interactive, w_int, caps).await;
        router.attach(2, AttachMode::Observer, w_obs, caps).await;

        let (perm_handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            perm_handler
                .check(&PermissionRequest {
                    tool_name: "bash",
                    arguments: &json!({}),
                    tool_call_id: None,
                    summary: Some("bash"),
                    reason: Some("test"),
                    read_only: Some(false),
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });
        let pending = perm_rx.recv().await.expect("pending perm");
        let req_id = router
            .request_permission(pending, Path::new("/work"), true)
            .await
            .expect("ok")
            .expect("req_id");
        _ = rx_int.recv().await.expect("delivered to interactive");

        // Observer client (2) and unattached client (99) must be rejected.
        let allow_resp = RpcResponse::ok(
            json!(req_id),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
        );
        assert!(!router.resolve_permission_response(2, &allow_resp).await);
        assert!(!router.resolve_permission_response(99, &allow_resp).await);
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingPermission)
        );

        // Authorized interactive client (1) resolves it cleanly.
        assert!(router.resolve_permission_response(1, &allow_resp).await);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);

        // Same authorization check for elicitation.
        let r_clone = Arc::clone(&router);
        let elicit_task = tokio::spawn(async move {
            r_clone
                .request_elicitation(
                    ElicitationRequest {
                        message: "Confirm?".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "ok": { "type": "boolean" } },
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });
        let elicit_frame: Value =
            serde_json::from_str(&rx_int.recv().await.expect("elicit")).expect("json");
        let elicit_id = elicit_frame["id"].as_str().expect("id").to_owned();
        let accept = RpcResponse::ok(json!(elicit_id), json!({ "action": "accept" }));
        assert!(!router.resolve_elicitation_response(2, &accept).await);
        assert!(!router.resolve_elicitation_response(99, &accept).await);
        assert!(router.resolve_elicitation_response(1, &accept).await);
        assert_eq!(
            elicit_task.await.expect("join"),
            Ok(ElicitationOutcome::Accept { content: None })
        );
    }

    #[test]
    fn permission_and_elicitation_parsers_validate_offered_options_and_outcomes() {
        let offered = |id: &str| matches!(id, "allow_once" | "reject_once");
        let allow_once = RpcResponse::ok(
            json!("ox-perm-1"),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
        );
        assert_eq!(
            parse_permission_decision(&allow_once, offered),
            (PermissionDecision::Allow, PermissionDecisionScope::Once)
        );

        // Unoffered `allow_always` must fail closed to Deny.
        let unoffered = RpcResponse::ok(
            json!("ox-perm-2"),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_always" } }),
        );
        assert_eq!(
            parse_permission_decision(&unoffered, offered),
            (PermissionDecision::Deny, PermissionDecisionScope::Once)
        );

        // RPC error fails closed to Deny.
        let rpc_err = RpcResponse::err(json!("ox-perm-3"), RpcError::internal_error("boom"));
        assert_eq!(
            parse_permission_decision(&rpc_err, offered),
            (PermissionDecision::Deny, PermissionDecisionScope::Once)
        );

        // Elicitation outcome parser handles accept (object content), decline, cancel, and invalid.
        let mut expected_content = BTreeMap::new();
        expected_content.insert("ok".to_owned(), json!(true));
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "accept", "content": { "ok": true } })),
            Ok(ElicitationOutcome::Accept {
                content: Some(expected_content),
            })
        );
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "decline" })),
            Ok(ElicitationOutcome::Decline)
        );
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "cancel" })),
            Ok(ElicitationOutcome::Cancel)
        );
        assert!(matches!(
            parse_elicitation_outcome(&json!({ "action": "unknown" })),
            Err(ElicitationError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn broadcast_permission_does_not_deny_when_concurrent_client_attaches() {
        let router = Arc::new(
            AttachedClientRouter::new(
                "session-1".to_owned(),
                DetachedPermissionPolicy::Deny,
                Arc::new(AtomicU64::new(1)),
                Arc::new(AtomicU64::new(1)),
            )
            .with_drop_on_full(false),
        );
        let caps = AcpClientCapabilities::default();

        // Client 1 has a full capacity-1 outbound channel so send_raw_line blocks until dropped.
        let (w1, rx1, _c1) = OutboundWriter::channel_with_capacity(1);
        assert_eq!(
            w1.try_send_line(r#"{"filler":1}"#.to_owned()),
            crate::writer::TrySendStatus::Sent
        );
        router.attach(1, AttachMode::Interactive, w1, caps).await;

        let (perm_handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            perm_handler
                .check(&PermissionRequest {
                    tool_name: "bash",
                    arguments: &json!({}),
                    tool_call_id: None,
                    summary: Some("bash"),
                    reason: Some("test"),
                    read_only: Some(false),
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });
        let pending = perm_rx.recv().await.expect("pending perm");

        let r_clone = Arc::clone(&router);
        let req_task = tokio::spawn(async move {
            r_clone
                .request_permission(pending, Path::new("/work"), true)
                .await
        });
        tokio::task::yield_now().await;

        // Client 2 attaches concurrently and receives the pending permission while client 1 fails.
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        router.attach(2, AttachMode::Interactive, w2, caps).await;
        let delivered_frame: Value =
            serde_json::from_str(&rx2.recv().await.expect("client 2 receives prompt"))
                .expect("json");
        let req_id = delivered_frame["id"].as_str().expect("req id").to_owned();

        drop(rx1);
        let req_res = req_task.await.expect("join req_task");
        assert_eq!(req_res, Ok(Some(req_id.clone())));

        let allow_resp = RpcResponse::ok(
            json!(req_id),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
        );
        assert!(router.resolve_permission_response(2, &allow_resp).await);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn broadcast_elicitation_does_not_cancel_when_concurrent_client_attaches() {
        let router = Arc::new(
            AttachedClientRouter::new(
                "session-1".to_owned(),
                DetachedPermissionPolicy::Deny,
                Arc::new(AtomicU64::new(1)),
                Arc::new(AtomicU64::new(1)),
            )
            .with_drop_on_full(false),
        );
        let caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: true,
                url: false,
            },
            ..AcpClientCapabilities::default()
        };

        let (w1, rx1, _c1) = OutboundWriter::channel_with_capacity(1);
        assert_eq!(
            w1.try_send_line(r#"{"filler":1}"#.to_owned()),
            crate::writer::TrySendStatus::Sent
        );
        router.attach(1, AttachMode::Interactive, w1, caps).await;

        let r_clone = Arc::clone(&router);
        let elicit_task = tokio::spawn(async move {
            r_clone
                .request_elicitation(
                    ElicitationRequest {
                        message: "Confirm?".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "ok": { "type": "boolean" } },
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });
        tokio::task::yield_now().await;

        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        router.attach(2, AttachMode::Interactive, w2, caps).await;
        let delivered_frame: Value =
            serde_json::from_str(&rx2.recv().await.expect("client 2 receives elicitation"))
                .expect("json");
        let req_id = delivered_frame["id"].as_str().expect("req id").to_owned();

        drop(rx1);
        tokio::task::yield_now().await;

        let accept_resp = RpcResponse::ok(json!(req_id), json!({ "action": "accept" }));
        assert!(router.resolve_elicitation_response(2, &accept_resp).await);
        assert_eq!(
            elicit_task.await.expect("join elicit_task"),
            Ok(ElicitationOutcome::Accept { content: None })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_to_observer_downgrade_cancels_prompts_and_runs_detached_policy() {
        // 1. Under Deny policy, downgrading the sole interactive client to Observer cancels the
        //    pending permission on that client and immediately resolves it to Deny.
        let deny_router = new_router(DetachedPermissionPolicy::Deny);
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let form_caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: true,
                url: false,
            },
            ..AcpClientCapabilities::default()
        };
        deny_router
            .attach(1, AttachMode::Interactive, w1.clone(), form_caps)
            .await;

        let (handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            let args = json!({ "command": "echo hi" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        });
        let pending = perm_rx.recv().await.expect("pending perm");
        let perm_id = deny_router
            .request_permission(pending, Path::new("/tmp"), false)
            .await
            .expect("ok")
            .expect("perm_id");
        _ = rx1.recv().await.expect("initial perm request");

        deny_router
            .attach(1, AttachMode::Observer, w1, form_caps)
            .await;
        let cancel: Value =
            serde_json::from_str(&rx1.recv().await.expect("cancel on downgrade")).expect("json");
        assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(cancel["params"]["requestId"], perm_id);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Deny);
        assert_eq!(deny_router.waiting_state(), None);

        // 2. Under ParkWithTimeout policy, downgrading to Observer cancels on the client and arms
        //    the park timeout timer instead of deadlocking forever.
        let park_router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
            Duration::from_secs(10),
        )));
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        park_router
            .attach(1, AttachMode::Interactive, w2.clone(), form_caps)
            .await;

        let (handler2, mut perm_rx2) = permission_channel();
        let check_task2 = tokio::spawn(async move {
            let args = json!({ "command": "echo park" });
            handler2.check(&PermissionRequest::new("bash", &args)).await
        });
        let pending2 = perm_rx2.recv().await.expect("pending perm 2");
        let perm_id2 = park_router
            .request_permission(pending2, Path::new("/tmp"), false)
            .await
            .expect("ok")
            .expect("perm_id2");
        _ = rx2.recv().await.expect("initial perm 2");

        let elicit_router = Arc::clone(&park_router);
        let elicit_task = tokio::spawn(async move {
            elicit_router
                .request_elicitation(
                    ElicitationRequest {
                        message: "Confirm?".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "ok": { "type": "boolean" } },
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });
        let elicit_frame: Value =
            serde_json::from_str(&rx2.recv().await.expect("initial elicit")).expect("json");
        let elicit_id = elicit_frame["id"].as_str().expect("elicit id").to_owned();

        // Downgrade client 1 to Observer -> both pending prompts cancel on client 1 and arm timers.
        park_router
            .attach(1, AttachMode::Observer, w2, form_caps)
            .await;
        let mut cancelled_ids = std::collections::HashSet::new();
        for _ in 0..2 {
            let msg: Value =
                serde_json::from_str(&rx2.recv().await.expect("downgrade cancel")).expect("json");
            assert_eq!(msg["method"], ACP_CANCEL_REQUEST_METHOD);
            cancelled_ids.insert(msg["params"]["requestId"].as_str().expect("id").to_owned());
        }
        assert!(cancelled_ids.contains(&perm_id2));
        assert!(cancelled_ids.contains(&elicit_id));

        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(check_task2.await.expect("join2"), PermissionDecision::Deny);
        assert_eq!(
            elicit_task.await.expect("join elicit"),
            Err(ElicitationError::Cancelled)
        );
        assert_eq!(park_router.waiting_state(), None);
    }

    #[tokio::test]
    async fn interactive_elicitation_capability_drop_cancels_elicitation_and_keeps_permission() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let form_caps = AcpClientCapabilities {
            elicitation: ClientElicitationCapabilities {
                form: true,
                url: false,
            },
            ..AcpClientCapabilities::default()
        };
        router
            .attach(1, AttachMode::Interactive, w1.clone(), form_caps)
            .await;

        let (handler, mut perm_rx) = permission_channel();
        let perm_task = tokio::spawn(async move {
            let args = json!({ "command": "echo keep" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        });
        let pending = perm_rx.recv().await.expect("pending perm");
        let perm_id = router
            .request_permission(pending, Path::new("/tmp"), false)
            .await
            .expect("ok")
            .expect("perm_id");
        _ = rx1.recv().await.expect("initial perm");

        let elicit_router = Arc::clone(&router);
        let elicit_task = tokio::spawn(async move {
            elicit_router
                .request_elicitation(
                    ElicitationRequest {
                        message: "Provide token?".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "token": { "type": "string" } },
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });
        let elicit_frame: Value =
            serde_json::from_str(&rx1.recv().await.expect("initial elicit")).expect("json");
        let elicit_id = elicit_frame["id"].as_str().expect("elicit id").to_owned();

        // Re-attach client 1 as Interactive without form elicitation capability: elicitation
        // cancels and runs the detached Deny policy, while the pending permission remains active.
        router
            .attach(
                1,
                AttachMode::Interactive,
                w1,
                AcpClientCapabilities::default(),
            )
            .await;
        let cancel: Value =
            serde_json::from_str(&rx1.recv().await.expect("elicit cancel")).expect("json");
        assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(cancel["params"]["requestId"], elicit_id);
        assert_eq!(
            elicit_task.await.expect("join elicit"),
            Err(ElicitationError::Cancelled)
        );
        assert!(!perm_task.is_finished(), "permission must remain pending");
        assert_eq!(
            router.waiting_state(),
            Some(SessionActivityState::WaitingPermission)
        );

        assert!(
            router
                .resolve_permission_response(
                    1,
                    &RpcResponse::ok(
                        json!(perm_id),
                        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
                    ),
                )
                .await
        );
        assert_eq!(
            perm_task.await.expect("join perm"),
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn stalled_full_client_does_not_block_healthy_client_in_multi_client_mode() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let caps = AcpClientCapabilities::default();

        // Client 1 has a full capacity-1 channel and never reads from `_rx1`.
        let (w1, _rx1, _c1) = OutboundWriter::channel_with_capacity(1);
        assert_eq!(
            w1.try_send_line(r#"{"filler":1}"#.to_owned()),
            crate::writer::TrySendStatus::Sent
        );
        router.attach(1, AttachMode::Interactive, w1, caps).await;

        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        router.attach(2, AttachMode::Interactive, w2, caps).await;

        let (perm_handler, mut perm_rx) = permission_channel();
        let check_task = tokio::spawn(async move {
            perm_handler
                .check(&PermissionRequest {
                    tool_name: "bash",
                    arguments: &json!({}),
                    tool_call_id: None,
                    summary: Some("bash"),
                    reason: Some("test"),
                    read_only: Some(false),
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });
        let pending = perm_rx.recv().await.expect("pending perm");

        let req_id = tokio::time::timeout(
            Duration::from_secs(1),
            router.request_permission(pending, Path::new("/work"), true),
        )
        .await
        .expect("broadcast must not block on stalled client 1")
        .expect("permission delivered to healthy client 2")
        .expect("req id");

        assert_eq!(
            router.attached_client_count(),
            1,
            "stalled client 1 must be evicted on full channel"
        );

        let delivered: Value =
            serde_json::from_str(&rx2.recv().await.expect("client 2 receives prompt"))
                .expect("json");
        assert_eq!(delivered["id"], req_id);

        let allow_resp = RpcResponse::ok(
            json!(req_id),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
        );
        assert!(router.resolve_permission_response(2, &allow_resp).await);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn evicting_stalled_client_applies_detached_policy_to_earlier_pending_prompt() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        let caps = AcpClientCapabilities::default();

        // Client 1 has capacity 1: P1 fills its channel, then P2 hits Full and evicts client 1.
        let (w1, _rx1, _c1) = OutboundWriter::channel_with_capacity(1);
        router.attach(1, AttachMode::Interactive, w1, caps).await;

        let (perm_handler, mut perm_rx) = permission_channel();
        let h1 = perm_handler.clone();
        let p1_task = tokio::spawn(async move {
            h1.check(&PermissionRequest {
                tool_name: "bash",
                arguments: &json!({ "command": "echo p1" }),
                tool_call_id: None,
                summary: Some("p1"),
                reason: None,
                read_only: Some(false),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await
        });
        let p1_pending = perm_rx.recv().await.expect("p1 pending");
        let p1_id = router
            .request_permission(p1_pending, Path::new("/work"), true)
            .await
            .expect("p1 delivered")
            .expect("p1 id");
        assert_ne!(p1_id, "");

        let p2_task = tokio::spawn(async move {
            perm_handler
                .check(&PermissionRequest {
                    tool_name: "bash",
                    arguments: &json!({ "command": "echo p2" }),
                    tool_call_id: None,
                    summary: Some("p2"),
                    reason: None,
                    read_only: Some(false),
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });
        let p2_pending = perm_rx.recv().await.expect("p2 pending");
        let p2_res = router
            .request_permission(p2_pending, Path::new("/work"), true)
            .await;
        assert_eq!(
            p2_res,
            Err(()),
            "p2 must fail closed when sole client is evicted"
        );
        assert_eq!(router.attached_client_count(), 0);
        assert_eq!(
            p1_task.await.expect("join p1"),
            PermissionDecision::Deny,
            "evicting sole client during P2 must deny earlier pending P1 under Deny policy"
        );
        assert_eq!(p2_task.await.expect("join p2"), PermissionDecision::Deny);
    }

    #[tokio::test]
    async fn attached_session_capabilities_unions_live_clients_and_skips_closed() {
        let router = new_router(DetachedPermissionPolicy::Deny);
        assert_eq!(router.attached_session_capabilities(), None);

        let (w1, _rx1, _c1) = OutboundWriter::channel();
        let caps1 = AcpClientCapabilities {
            session: ClientSessionCapabilities {
                notices: true,
                compaction: false,
                team: false,
            },
            ..AcpClientCapabilities::default()
        };
        router.attach(1, AttachMode::Observer, w1, caps1).await;

        let (w2, rx2, _c2) = OutboundWriter::channel();
        let caps2 = AcpClientCapabilities {
            session: ClientSessionCapabilities {
                notices: false,
                compaction: true,
                team: true,
            },
            ..AcpClientCapabilities::default()
        };
        router.attach(2, AttachMode::Interactive, w2, caps2).await;

        assert_eq!(
            router.attached_session_capabilities(),
            Some(ClientSessionCapabilities {
                notices: true,
                compaction: true,
                team: true,
            })
        );

        // Dropping rx2 closes writer 2, so its capabilities are excluded from the union.
        drop(rx2);
        assert_eq!(
            router.attached_session_capabilities(),
            Some(ClientSessionCapabilities {
                notices: true,
                compaction: false,
                team: false,
            })
        );
    }
}
