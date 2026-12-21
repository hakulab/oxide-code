//! Pending ACP permission and in-flight command cancellation registries.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ox_core::agent::CancellationToken;
use ox_core::hooks::PermissionDecision;
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use serde_json::Value;

use crate::permissions::PendingAcpPermission;

/// Static descriptor for one ACP permission prompt option.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct PermissionOption {
    #[serde(rename = "optionId")]
    id: &'static str,
    name: &'static str,
    kind: &'static str,
}

const EXIT_PLAN_MODE_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Exit plan mode",
        kind: "allow_once",
    },
    PermissionOption {
        id: "reject_once",
        name: "Stay in plan mode",
        kind: "reject_once",
    },
];

pub(super) const CACHEABLE_PERMISSION_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Allow once",
        kind: "allow_once",
    },
    PermissionOption {
        id: "allow_always",
        name: "Allow in this session",
        kind: "allow_always",
    },
    PermissionOption {
        id: "reject_once",
        name: "Deny",
        kind: "reject_once",
    },
    PermissionOption {
        id: "reject_always",
        name: "Deny in this session",
        kind: "reject_always",
    },
];

const UNCACHEABLE_PERMISSION_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Allow once",
        kind: "allow_once",
    },
    PermissionOption {
        id: "reject_once",
        name: "Deny",
        kind: "reject_once",
    },
];

/// Registered pending permission paired with the exact options offered to the client.
#[derive(Debug)]
pub(crate) struct RegisteredPermission {
    pending: PendingAcpPermission,
    offered_options: &'static [PermissionOption],
    session_scope: Option<String>,
}

impl RegisteredPermission {
    pub(crate) fn offers_option(&self, option_id: &str) -> bool {
        self.offered_options.iter().any(|opt| opt.id == option_id)
    }

    pub(crate) fn record_session_decision(&self, decision: PermissionDecision) {
        self.pending.record_session_decision(decision);
    }

    pub(crate) fn respond(self, decision: PermissionDecision) {
        self.pending.respond(decision);
    }
}

/// Shared registry mapping `ox-perm-*` JSON-RPC request IDs to pending permission checks.
#[derive(Debug)]
pub(crate) struct PendingPermissionRegistry {
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, RegisteredPermission>>,
}

impl PendingPermissionRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Removes and returns the pending permission registered under `id`, if present.
    pub(crate) fn take(&self, id: &str) -> Option<RegisteredPermission> {
        lock_unpoisoned(&self.pending).remove(id)
    }

    pub(crate) fn register(
        &self,
        pending: PendingAcpPermission,
        offered_options: &'static [PermissionOption],
    ) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("ox-perm-{id}");
        lock_unpoisoned(&self.pending).insert(
            req_id.clone(),
            RegisteredPermission {
                pending,
                offered_options,
                session_scope: None,
            },
        );
        req_id
    }

    pub(super) fn mark_session_scoped(&self, id: &str, session_id: &str) {
        if let Some(entry) = lock_unpoisoned(&self.pending).get_mut(id) {
            entry.session_scope = Some(session_id.to_owned());
        }
    }

    pub(super) fn deny_for_session(&self, session_id: &str) {
        let to_deny: Vec<RegisteredPermission> = {
            let mut guard = lock_unpoisoned(&self.pending);
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.session_scope.as_deref() == Some(session_id))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
        };
        for entry in to_deny {
            entry.respond(PermissionDecision::Deny);
        }
    }
}

#[derive(Default)]
pub(super) struct InFlightCommandRegistry {
    next_id: AtomicU64,
    tasks: Mutex<HashMap<u64, (Option<Value>, CancellationToken)>>,
}

impl InFlightCommandRegistry {
    pub(super) fn register(
        self: &Arc<Self>,
        request_id: Option<Value>,
        cancel: CancellationToken,
    ) -> InFlightCommandGuard {
        let task_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.tasks).insert(task_id, (request_id, cancel));
        InFlightCommandGuard {
            registry: Arc::clone(self),
            task_id,
        }
    }

    pub(super) fn cancel_request(&self, target_id: &Value) -> bool {
        let mut tasks = lock_unpoisoned(&self.tasks);
        let matching_keys: Vec<u64> = tasks
            .iter()
            .filter_map(|(&key, (req_id, _))| (req_id.as_ref() == Some(target_id)).then_some(key))
            .collect();
        let mut cancelled = false;
        for key in matching_keys {
            if let Some((_, token)) = tasks.remove(&key) {
                token.cancel();
                cancelled = true;
            }
        }
        cancelled
    }

    pub(super) fn cancel_all(&self) {
        let drained: Vec<_> = lock_unpoisoned(&self.tasks).drain().collect();
        for (_, (_, token)) in drained {
            token.cancel();
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        lock_unpoisoned(&self.tasks).is_empty()
    }
}

pub(super) struct InFlightCommandGuard {
    registry: Arc<InFlightCommandRegistry>,
    task_id: u64,
}

impl Drop for InFlightCommandGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.registry.tasks).remove(&self.task_id);
    }
}

pub(super) fn deny_active_permissions(
    permissions: &PendingPermissionRegistry,
    active_perm_ids: &mut HashSet<String>,
) {
    for req_id in active_perm_ids.drain() {
        if let Some(pending) = permissions.take(&req_id) {
            pending.respond(PermissionDecision::Deny);
        }
    }
}

pub(crate) fn permission_options_for(
    tool_name: &str,
    cacheable: bool,
) -> &'static [PermissionOption] {
    if tool_name == EXIT_PLAN_MODE_TOOL_NAME {
        EXIT_PLAN_MODE_OPTIONS
    } else if cacheable {
        CACHEABLE_PERMISSION_OPTIONS
    } else {
        UNCACHEABLE_PERMISSION_OPTIONS
    }
}
