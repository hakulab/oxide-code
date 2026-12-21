mod complete;
mod invoke_tool;
mod mailbox_and_hints;
mod tasks;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use ox_core::hooks::PermissionDecision;
use ox_core::test_support::{ScriptedWire, TEST_MODEL};

use super::WorkspaceHostCallback;

fn test_callback(workdir: &Path) -> WorkspaceHostCallback {
    WorkspaceHostCallback::new(
        workdir.to_path_buf(),
        Arc::new(ScriptedWire::from_turns([])),
        TEST_MODEL.to_owned(),
        None,
        None,
    )
}

struct CountingCallbackHandler {
    decision: PermissionDecision,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for CountingCallbackHandler {
    async fn check(&self, _request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}
