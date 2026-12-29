//! Permission request routing, pending-permission state, and detached-policy transitions for
//! [`AttachedClientRouter`].

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_jsonrpc::{Request as RpcRequest, Response as RpcResponse};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::{
    AttachMode, AttachedClientRouter, DetachedPermissionPolicy, broadcast_to_targets,
    collect_delivered_writers, remove_clients, resolve_detached_after_broadcast,
    resolve_detached_transitions, send_cancel_notifications,
};
use crate::event_bus::ClientId;
use crate::permissions::{PendingAcpPermission, classify_tool_kind, format_tool_title};
use crate::session_worker::{PermissionOption, permission_options_for};
use crate::updates::extract_tool_locations;
use crate::writer::OutboundWriter;

/// Prefix applied to all server-originated permission request IDs.
pub(crate) const PERMISSION_RPC_ID_PREFIX: &str = "ox-perm-";

pub(super) struct PendingPermissionEntry {
    pending: PendingAcpPermission,
    offered_options: &'static [PermissionOption],
    request: RpcRequest,
    delivered_to: HashSet<ClientId>,
    session_scoped: bool,
    timeout_task: Option<JoinHandle<()>>,
}

impl PendingPermissionEntry {
    pub(super) fn remove_client(&mut self, client_id: ClientId) {
        self.delivered_to.remove(&client_id);
    }

    fn cancel_timeout(&mut self) {
        if let Some(handle) = self.timeout_task.take() {
            handle.abort();
        }
    }
}

impl AttachedClientRouter {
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

    pub(super) fn apply_detached_permission_policy(
        self: &Arc<Self>,
        pending_permissions: &mut HashMap<String, PendingPermissionEntry>,
        has_interactive: bool,
    ) -> Vec<PendingAcpPermission> {
        if has_interactive {
            return Vec::new();
        }
        let mut denied_perms = Vec::new();
        match self.detached_policy {
            DetachedPermissionPolicy::Deny => {
                for (_, mut entry) in pending_permissions.drain() {
                    entry.cancel_timeout();
                    denied_perms.push(entry.pending);
                }
            }
            DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                if let Some(dur) = timeout.filter(|d| !d.is_zero()) {
                    for (req_id, entry) in pending_permissions {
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
        denied_perms
    }
}

pub(super) fn reconcile_client_permissions(
    pending_permissions: &mut HashMap<String, PendingPermissionEntry>,
    client_id: ClientId,
    mode: AttachMode,
    to_send: &mut Vec<RpcRequest>,
    cancel_ids: &mut Vec<String>,
) {
    if mode == AttachMode::Interactive {
        for entry in pending_permissions.values_mut() {
            entry.cancel_timeout();
            if entry.delivered_to.insert(client_id) {
                to_send.push(entry.request.clone());
            }
        }
    } else {
        for (req_id, entry) in pending_permissions {
            if entry.delivered_to.remove(&client_id) {
                cancel_ids.push(req_id.clone());
            }
        }
    }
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

pub(super) fn parse_permission_decision(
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
