//! Elicitation request routing, pending-elicitation state, and detached-policy transitions for
//! [`AttachedClientRouter`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::elicitation::{
    ElicitationError, ElicitationHandler, ElicitationMode, ElicitationOutcome, ElicitationRequest,
    validate_form_schema,
};
use ox_jsonrpc::{Request as RpcRequest, Response as RpcResponse};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{
    AttachMode, AttachedClientRouter, DetachedPermissionPolicy, broadcast_to_targets,
    collect_delivered_writers, remove_clients, resolve_detached_after_broadcast,
    resolve_detached_transitions, send_cancel_notifications,
};
use crate::event_bus::ClientId;
use crate::server::protocol::AcpClientCapabilities;
use crate::writer::OutboundWriter;

/// Prefix applied to all server-originated elicitation request IDs.
pub(crate) const ELICITATION_RPC_ID_PREFIX: &str = "ox-elicit-";

pub(super) struct PendingElicitationEntry {
    mode: ElicitationKind,
    request: RpcRequest,
    delivered_to: HashSet<ClientId>,
    reply_tx: oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>,
    timeout_task: Option<JoinHandle<()>>,
}

impl PendingElicitationEntry {
    pub(super) fn remove_client(&mut self, client_id: ClientId) {
        self.delivered_to.remove(&client_id);
    }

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

impl AttachedClientRouter {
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

    pub(super) fn apply_detached_elicitation_policy(
        self: &Arc<Self>,
        pending_elicitations: &mut HashMap<String, PendingElicitationEntry>,
        has_form_client: bool,
        has_url_client: bool,
    ) -> Vec<oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>> {
        let mut elicit_ids_to_cancel = Vec::new();
        for (req_id, entry) in pending_elicitations.iter_mut() {
            let has_capable = match entry.mode {
                ElicitationKind::Form => has_form_client,
                ElicitationKind::Url => has_url_client,
            };
            if has_capable {
                continue;
            }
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
        let mut cancelled_elicits = Vec::with_capacity(elicit_ids_to_cancel.len());
        for req_id in elicit_ids_to_cancel {
            if let Some(mut entry) = pending_elicitations.remove(&req_id) {
                entry.cancel_timeout();
                cancelled_elicits.push(entry.reply_tx);
            }
        }
        cancelled_elicits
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

pub(super) fn reconcile_client_elicitations(
    pending_elicitations: &mut HashMap<String, PendingElicitationEntry>,
    client_id: ClientId,
    mode: AttachMode,
    caps: AcpClientCapabilities,
    to_send: &mut Vec<RpcRequest>,
    cancel_ids: &mut Vec<String>,
) {
    if mode == AttachMode::Interactive {
        for (req_id, entry) in pending_elicitations {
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
        for (req_id, entry) in pending_elicitations {
            if entry.delivered_to.remove(&client_id) {
                cancel_ids.push(req_id.clone());
            }
        }
    }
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

pub(super) fn parse_elicitation_outcome(
    value: &Value,
) -> Result<ElicitationOutcome, ElicitationError> {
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
