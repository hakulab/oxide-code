//! Permission option descriptors and in-flight command cancellation registry.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ox_core::agent::CancellationToken;
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use super::SessionCommand;
use crate::event_bus::ClientId;

/// Static descriptor for one ACP permission prompt option.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct PermissionOption {
    #[serde(rename = "optionId")]
    id: &'static str,
    name: &'static str,
    kind: &'static str,
}

impl PermissionOption {
    pub(crate) const fn id(self) -> &'static str {
        self.id
    }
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

const CACHEABLE_PERMISSION_OPTIONS: &[PermissionOption] = &[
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

struct InFlightTaskEntry {
    client_id: ClientId,
    request_id: Option<Value>,
    cancel: CancellationToken,
}

pub(super) struct InFlightCommandRegistry {
    next_id: AtomicU64,
    tasks: Mutex<HashMap<u64, InFlightTaskEntry>>,
    cmd_tx: mpsc::WeakUnboundedSender<SessionCommand>,
}

impl InFlightCommandRegistry {
    pub(super) fn new(cmd_tx: mpsc::WeakUnboundedSender<SessionCommand>) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            tasks: Mutex::new(HashMap::new()),
            cmd_tx,
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        client_id: ClientId,
        request_id: Option<Value>,
        cancel: CancellationToken,
    ) -> InFlightCommandGuard {
        let task_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.tasks).insert(
            task_id,
            InFlightTaskEntry {
                client_id,
                request_id,
                cancel,
            },
        );
        InFlightCommandGuard {
            registry: Arc::clone(self),
            task_id,
        }
    }

    pub(super) fn cancel_request(&self, client_id: ClientId, target_id: &Value) -> bool {
        let mut tasks = lock_unpoisoned(&self.tasks);
        let matching_keys: Vec<u64> = tasks
            .iter()
            .filter_map(|(&key, entry)| {
                (entry.client_id == client_id && entry.request_id.as_ref() == Some(target_id))
                    .then_some(key)
            })
            .collect();
        let mut cancelled = false;
        for key in matching_keys {
            if let Some(entry) = tasks.remove(&key) {
                entry.cancel.cancel();
                cancelled = true;
            }
        }
        cancelled
    }

    pub(super) fn cancel_all(&self) {
        let drained: Vec<_> = lock_unpoisoned(&self.tasks).drain().collect();
        for (_, entry) in drained {
            entry.cancel.cancel();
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
        let became_empty = {
            let mut tasks = lock_unpoisoned(&self.registry.tasks);
            tasks.remove(&self.task_id).is_some() && tasks.is_empty()
        };
        if became_empty && let Some(tx) = self.registry.cmd_tx.upgrade() {
            _ = tx.send(SessionCommand::CheckAutoClose);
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
