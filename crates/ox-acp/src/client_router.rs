//! Multi-client permission and elicitation arbitration router for hosted ACP sessions.

mod elicitation;
mod permissions;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_core::elicitation::{ElicitationError, ElicitationOutcome};
use ox_core::hooks::PermissionDecision;
use ox_jsonrpc::{Notification as RpcNotification, Request as RpcRequest};
use ox_sys::sync::lock_unpoisoned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(crate) use self::elicitation::ELICITATION_RPC_ID_PREFIX;
pub use self::elicitation::SessionElicitationHandler;
use self::elicitation::{PendingElicitationEntry, reconcile_client_elicitations};
pub(crate) use self::permissions::PERMISSION_RPC_ID_PREFIX;
use self::permissions::{PendingPermissionEntry, reconcile_client_permissions};
use crate::ACP_CANCEL_REQUEST_METHOD;
use crate::event_bus::ClientId;
use crate::permissions::PendingAcpPermission;
use crate::server::protocol::AcpClientCapabilities;
use crate::session_worker::ClientSessionCapabilities;
use crate::writer::{OutboundWriter, TrySendStatus, WriteStatus};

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

struct RouterState {
    clients: HashMap<ClientId, AttachedClient>,
    pending_permissions: HashMap<String, PendingPermissionEntry>,
    pending_elicitations: HashMap<String, PendingElicitationEntry>,
}

#[derive(Clone, Copy)]
enum BroadcastKind {
    Permission,
    Elicitation,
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
            reconcile_client_permissions(
                &mut guard.pending_permissions,
                client_id,
                mode,
                &mut to_send,
                &mut cancel_ids,
            );
            reconcile_client_elicitations(
                &mut guard.pending_elicitations,
                client_id,
                mode,
                caps,
                &mut to_send,
                &mut cancel_ids,
            );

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
        resolve_detached_transitions(denied_perms, cancelled_elicits);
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

    async fn broadcast_and_reconcile(
        self: &Arc<Self>,
        kind: BroadcastKind,
        req_id: &str,
        rpc_req: &RpcRequest,
        targets: Vec<(ClientId, OutboundWriter)>,
        spawn_timeout: impl FnOnce(Duration) -> JoinHandle<()>,
    ) -> bool {
        let (any_written, failed_clients, evicted_clients) =
            broadcast_to_targets(rpc_req, targets, self.drop_on_full).await;
        let (denied_perms, cancelled_elicits, resolved_by_transition, should_deny) = {
            let mut guard = lock_unpoisoned(&self.state);
            let was_present = match kind {
                BroadcastKind::Permission => guard.pending_permissions.contains_key(req_id),
                BroadcastKind::Elicitation => guard.pending_elicitations.contains_key(req_id),
            };
            let (denied_perms, cancelled_elicits) = if evicted_clients.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                remove_clients(&mut guard, &evicted_clients);
                self.apply_detached_policy_transitions(&mut guard)
            };
            let entry = match kind {
                BroadcastKind::Permission => guard
                    .pending_permissions
                    .get_mut(req_id)
                    .map(PendingPermissionEntry::broadcast_parts_mut),
                BroadcastKind::Elicitation => guard
                    .pending_elicitations
                    .get_mut(req_id)
                    .map(PendingElicitationEntry::broadcast_parts_mut),
            };
            if let Some((delivered_to, timeout_task)) = entry {
                for cid in failed_clients {
                    delivered_to.remove(&cid);
                }
                let should_deny = !any_written
                    && resolve_detached_after_broadcast(
                        self.detached_policy,
                        delivered_to,
                        timeout_task,
                        spawn_timeout,
                    );
                (denied_perms, cancelled_elicits, false, should_deny)
            } else {
                let transitioned = match kind {
                    BroadcastKind::Permission => !denied_perms.is_empty(),
                    BroadcastKind::Elicitation => !cancelled_elicits.is_empty(),
                };
                (
                    denied_perms,
                    cancelled_elicits,
                    was_present && transitioned,
                    false,
                )
            }
        };
        resolve_detached_transitions(denied_perms, cancelled_elicits);
        if resolved_by_transition {
            return false;
        }
        if should_deny {
            match kind {
                BroadcastKind::Permission => self.deny_permission(req_id).await,
                BroadcastKind::Elicitation => self.cancel_elicitation(req_id).await,
            }
            return false;
        }
        true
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

        let denied_perms =
            self.apply_detached_permission_policy(&mut guard.pending_permissions, has_interactive);
        let cancelled_elicits = self.apply_detached_elicitation_policy(
            &mut guard.pending_elicitations,
            has_form_client,
            has_url_client,
        );
        (denied_perms, cancelled_elicits)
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
            entry.remove_client(cid);
        }
        for entry in guard.pending_elicitations.values_mut() {
            entry.remove_client(cid);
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

#[cfg(test)]
mod tests;
