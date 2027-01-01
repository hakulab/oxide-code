//! Generic pending-broadcast map backing permission and elicitation arbitration in
//! [`AttachedClientRouter`](super::AttachedClientRouter).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use ox_jsonrpc::Request as RpcRequest;
use tokio::task::JoinHandle;

use super::{AttachMode, AttachedClient, DetachedPermissionPolicy};
use crate::event_bus::ClientId;
use crate::writer::OutboundWriter;

pub(super) enum RegisterOutcome<T> {
    Broadcast(Vec<(ClientId, OutboundWriter)>),
    Parked,
    DeniedDetached(T),
}

pub(super) struct PendingBroadcastEntry<T> {
    payload: Option<T>,
    request: RpcRequest,
    delivered_to: HashSet<ClientId>,
    timeout_task: Option<JoinHandle<()>>,
}

impl<T> PendingBroadcastEntry<T> {
    fn payload(&self) -> &T {
        self.payload
            .as_ref()
            .expect("pending broadcast entry payload present")
    }

    fn take_payload(mut self) -> T {
        self.cancel_timeout();
        self.payload
            .take()
            .expect("pending broadcast entry payload present")
    }

    fn cancel_timeout(&mut self) {
        if let Some(handle) = self.timeout_task.take() {
            handle.abort();
        }
    }
}

impl<T> Drop for PendingBroadcastEntry<T> {
    fn drop(&mut self) {
        self.cancel_timeout();
    }
}

pub(super) struct PendingBroadcastMap<T> {
    detached_policy: DetachedPermissionPolicy,
    entries: HashMap<String, PendingBroadcastEntry<T>>,
}

impl<T> PendingBroadcastMap<T> {
    pub(super) fn new(detached_policy: DetachedPermissionPolicy) -> Self {
        Self {
            detached_policy,
            entries: HashMap::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn contains_key(&self, req_id: &str) -> bool {
        self.entries.contains_key(req_id)
    }

    pub(super) fn remove_client(&mut self, client_id: ClientId) {
        for entry in self.entries.values_mut() {
            entry.delivered_to.remove(&client_id);
        }
    }

    pub(super) fn register(
        &mut self,
        req_id: String,
        request: RpcRequest,
        payload: T,
        clients: &HashMap<ClientId, AttachedClient>,
        is_eligible: impl Fn(&AttachedClient, &T) -> bool,
        spawn_timeout: impl FnOnce(Duration) -> JoinHandle<()>,
    ) -> RegisterOutcome<T> {
        let targets: Vec<(ClientId, OutboundWriter)> = clients
            .iter()
            .filter(|(_, client)| is_eligible(client, &payload))
            .map(|(&id, client)| (id, client.writer.clone()))
            .collect();

        if targets.is_empty() {
            return match self.detached_policy {
                DetachedPermissionPolicy::Deny => RegisterOutcome::DeniedDetached(payload),
                DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                    let timeout_task = timeout.filter(|d| !d.is_zero()).map(spawn_timeout);
                    self.entries.insert(
                        req_id,
                        PendingBroadcastEntry {
                            payload: Some(payload),
                            request,
                            delivered_to: HashSet::new(),
                            timeout_task,
                        },
                    );
                    RegisterOutcome::Parked
                }
            };
        }

        let delivered_to: HashSet<ClientId> = targets.iter().map(|(id, _)| *id).collect();
        self.entries.insert(
            req_id,
            PendingBroadcastEntry {
                payload: Some(payload),
                request,
                delivered_to,
                timeout_task: None,
            },
        );
        RegisterOutcome::Broadcast(targets)
    }

    pub(super) fn reconcile_client(
        &mut self,
        client_id: ClientId,
        client: &AttachedClient,
        is_eligible: impl Fn(&AttachedClient, &T) -> bool,
        to_send: &mut Vec<RpcRequest>,
        cancel_ids: &mut Vec<String>,
    ) {
        for (req_id, entry) in &mut self.entries {
            if is_eligible(client, entry.payload()) {
                entry.cancel_timeout();
                if entry.delivered_to.insert(client_id) {
                    to_send.push(entry.request.clone());
                }
            } else if entry.delivered_to.remove(&client_id) {
                cancel_ids.push(req_id.clone());
            }
        }
    }

    pub(super) fn reconcile_after_broadcast(
        &mut self,
        req_id: &str,
        any_written: bool,
        failed_clients: &[ClientId],
        spawn_timeout: impl FnOnce(Duration) -> JoinHandle<()>,
    ) -> Option<bool> {
        let entry = self.entries.get_mut(req_id)?;
        for cid in failed_clients {
            entry.delivered_to.remove(cid);
        }
        if any_written || !entry.delivered_to.is_empty() {
            return Some(false);
        }
        let should_deny = match self.detached_policy {
            DetachedPermissionPolicy::Deny => true,
            DetachedPermissionPolicy::ParkWithTimeout(Some(dur)) if !dur.is_zero() => {
                if entry.timeout_task.is_none() {
                    entry.timeout_task = Some(spawn_timeout(dur));
                }
                false
            }
            DetachedPermissionPolicy::ParkWithTimeout(_) => false,
        };
        Some(should_deny)
    }

    pub(super) fn take_response(
        &mut self,
        req_id: &str,
        responding_client: ClientId,
        clients: &HashMap<ClientId, AttachedClient>,
    ) -> Option<(T, Vec<OutboundWriter>)> {
        let is_interactive = clients
            .get(&responding_client)
            .is_some_and(|c| c.mode == AttachMode::Interactive);
        let was_delivered = self
            .entries
            .get(req_id)
            .is_some_and(|e| e.delivered_to.contains(&responding_client));
        if !is_interactive || !was_delivered {
            return None;
        }
        let entry = self.entries.remove(req_id)?;
        let cancel_targets: Vec<OutboundWriter> = entry
            .delivered_to
            .iter()
            .filter(|&&cid| cid != responding_client)
            .filter_map(|cid| clients.get(cid).map(|c| c.writer.clone()))
            .collect();
        Some((entry.take_payload(), cancel_targets))
    }

    pub(super) fn drain_matching(
        &mut self,
        clients: &HashMap<ClientId, AttachedClient>,
        collect_cancel_writers: bool,
        predicate: impl Fn(&str, &T) -> bool,
    ) -> Vec<(String, T, Vec<OutboundWriter>)> {
        let ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(id, entry)| predicate(id, entry.payload()))
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = self.entries.remove(&id) {
                let cancel_targets = if collect_cancel_writers {
                    entry
                        .delivered_to
                        .iter()
                        .filter_map(|cid| clients.get(cid).map(|c| c.writer.clone()))
                        .collect()
                } else {
                    Vec::new()
                };
                out.push((id, entry.take_payload(), cancel_targets));
            }
        }
        out
    }

    pub(super) fn apply_detached_policy(
        &mut self,
        clients: &HashMap<ClientId, AttachedClient>,
        is_eligible: impl Fn(&AttachedClient, &T) -> bool,
        mut spawn_timeout: impl FnMut(String, Duration) -> JoinHandle<()>,
    ) -> Vec<T> {
        let mut ids_to_remove = Vec::new();
        for (req_id, entry) in &mut self.entries {
            if clients
                .values()
                .any(|client| is_eligible(client, entry.payload()))
            {
                continue;
            }
            match self.detached_policy {
                DetachedPermissionPolicy::Deny => {
                    ids_to_remove.push(req_id.clone());
                }
                DetachedPermissionPolicy::ParkWithTimeout(timeout) => {
                    if let Some(dur) = timeout.filter(|d| !d.is_zero())
                        && entry.timeout_task.is_none()
                    {
                        entry.timeout_task = Some(spawn_timeout(req_id.clone(), dur));
                    }
                }
            }
        }
        let mut removed = Vec::with_capacity(ids_to_remove.len());
        for req_id in ids_to_remove {
            if let Some(entry) = self.entries.remove(&req_id) {
                removed.push(entry.take_payload());
            }
        }
        removed
    }
}
