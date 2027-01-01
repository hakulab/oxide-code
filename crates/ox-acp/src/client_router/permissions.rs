//! Permission request routing and pending-permission payloads for [`AttachedClientRouter`].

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

use super::pending::RegisterOutcome;
use super::{
    AttachMode, AttachedClient, AttachedClientRouter, BroadcastKind, send_cancel_notifications,
};
use crate::event_bus::ClientId;
use crate::permissions::{PendingAcpPermission, classify_tool_kind, format_tool_title};
use crate::session_worker::{PermissionOption, permission_options_for};
use crate::updates::extract_tool_locations;
use crate::writer::OutboundWriter;

/// Prefix applied to all server-originated permission request IDs.
pub(crate) const PERMISSION_RPC_ID_PREFIX: &str = "ox-perm-";

pub(super) struct PermissionPayload {
    pub(super) pending: PendingAcpPermission,
    offered_options: &'static [PermissionOption],
    session_scoped: bool,
}

pub(super) fn is_permission_eligible(client: &AttachedClient, _: &PermissionPayload) -> bool {
    client.mode == AttachMode::Interactive && !client.writer.is_closed()
}

impl AttachedClientRouter {
    /// Broadcasts a tool permission request to all attached interactive clients, or parks or denies
    /// according to [`DetachedPermissionPolicy`](super::DetachedPermissionPolicy) when zero
    /// interactive clients are attached.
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

        let outcome = {
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            let router = Arc::clone(self);
            let timeout_req_id = req_id.clone();
            state.pending_permissions.register(
                req_id.clone(),
                rpc_req.clone(),
                PermissionPayload {
                    pending,
                    offered_options,
                    session_scoped,
                },
                &state.clients,
                is_permission_eligible,
                move |dur| spawn_permission_timeout(router, timeout_req_id, dur),
            )
        };

        match outcome {
            RegisterOutcome::DeniedDetached(payload) => {
                payload.pending.respond(PermissionDecision::Deny);
                Err(())
            }
            RegisterOutcome::Parked => Ok(Some(req_id)),
            RegisterOutcome::Broadcast(targets) => {
                self.broadcast_permission_request(req_id, rpc_req, targets)
                    .await
            }
        }
    }

    async fn broadcast_permission_request(
        self: &Arc<Self>,
        req_id: String,
        rpc_req: RpcRequest,
        targets: Vec<(ClientId, OutboundWriter)>,
    ) -> Result<Option<String>, ()> {
        let pending = self
            .broadcast_and_reconcile(
                BroadcastKind::Permission,
                &req_id,
                &rpc_req,
                targets,
                |dur| spawn_permission_timeout(Arc::clone(self), req_id.clone(), dur),
            )
            .await;
        pending.then_some(Some(req_id)).ok_or(())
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

        let Some((payload, cancel_targets)) = ({
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            state
                .pending_permissions
                .take_response(id_str, responding_client, &state.clients)
        }) else {
            return false;
        };

        let (decision, scope) = parse_permission_decision(resp, |option_id| {
            payload
                .offered_options
                .iter()
                .any(|opt| opt.id() == option_id)
        });
        if scope == PermissionDecisionScope::Session {
            payload.pending.record_session_decision(decision);
        }
        payload.pending.respond(decision);

        send_cancel_notifications(id_str, &cancel_targets, self.drop_on_full).await;
        true
    }

    /// Denies a specific pending permission and dismisses it on interactive clients when enabled.
    pub async fn deny_permission(&self, req_id: &str) {
        self.deny_matching_permissions(|id, _| id == req_id).await;
    }

    /// Denies all pending permissions registered on this session.
    pub async fn deny_all_permissions(&self) {
        self.deny_matching_permissions(|_, _| true).await;
    }

    /// Denies only session-scoped pending permissions (used by `session/cancel` and cleanup).
    pub async fn deny_session_scoped_permissions(&self) {
        self.deny_matching_permissions(|_, payload| payload.session_scoped)
            .await;
    }

    async fn deny_matching_permissions(
        &self,
        predicate: impl Fn(&str, &PermissionPayload) -> bool,
    ) {
        let to_deny = {
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            state.pending_permissions.drain_matching(
                &state.clients,
                self.emit_cancel_on_deny,
                predicate,
            )
        };
        for (id, payload, cancel_targets) in to_deny {
            payload.pending.respond(PermissionDecision::Deny);
            send_cancel_notifications(&id, &cancel_targets, self.drop_on_full).await;
        }
    }
}

pub(super) fn spawn_permission_timeout(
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
