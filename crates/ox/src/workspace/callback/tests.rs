mod complete;
mod invoke_tool;
mod mailbox_and_hints;
mod tasks;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use ox_core::agent::steering_channel;
use ox_core::catalog::ModelCatalog;
use ox_core::client::Wire;
use ox_core::config::AgentProfile;
use ox_core::hooks::PermissionDecision;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::ToolSpec;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HostCallback as _, HostCompleteResult,
    HostInvokeToolResult, PluginTaskEvent,
};
use ox_core::subagent::{AgentSpawner, ConfigModelResolver, ModelResolver, ResolvedModelTarget};
use ox_core::test_support::{ScriptedWire, TEST_MODEL};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use serde_json::{Value, json};

use super::{SessionContextUpdate, WorkspaceHostCallback};

pub(super) fn test_callback(workdir: &Path) -> WorkspaceHostCallback {
    WorkspaceHostCallback::new(
        workdir.to_path_buf(),
        Arc::new(ScriptedWire::from_turns([])),
        TEST_MODEL.to_owned(),
        None,
        None,
    )
}

pub(super) async fn invoke_tool_result(
    callback: &WorkspaceHostCallback,
    name: &str,
) -> HostInvokeToolResult {
    let val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": name, "arguments": {} }),
        )
        .await
        .expect("invoke_tool returns structured result");
    serde_json::from_value(val).expect("deserialize invoke_tool result")
}

pub(super) async fn complete_prompt(callback: &WorkspaceHostCallback, params: Value) -> String {
    let val = callback
        .handle_request(HOST_METHOD_COMPLETE, params)
        .await
        .expect("host/complete should succeed");
    serde_json::from_value::<HostCompleteResult>(val)
        .expect("deserialize HostCompleteResult")
        .content
}

pub(super) fn test_profile_resolver(
    wire: &Arc<ScriptedWire>,
    default_model: &str,
    profile_name: &str,
    profile_model: &str,
) -> Arc<dyn ModelResolver> {
    let profile = AgentProfile {
        model: Some(profile_model.to_owned()),
        ..Default::default()
    };
    Arc::new(ConfigModelResolver::new(
        Arc::clone(wire) as Arc<dyn Wire>,
        None,
        ResolvedModelTarget {
            wire: Arc::clone(wire) as Arc<dyn Wire>,
            model: default_model.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::from([(profile_name.to_owned(), profile)]),
        ModelCatalog::default(),
    ))
}

pub(super) fn test_task_callback(
    workdir: &Path,
    task_tx: tokio::sync::mpsc::UnboundedSender<PluginTaskEvent>,
) -> (Arc<WorkspaceHostCallback>, Arc<AgentMailbox>) {
    let callback = Arc::new(test_callback(workdir).with_task_event_sender(Some(task_tx)));
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    let (worker_tx, _worker_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    _ = mailbox.register("worker-1", worker_tx);
    callback.set_mailbox(Some(Arc::clone(&mailbox)));
    (callback, mailbox)
}

pub(super) fn register_test_session(
    callback: &WorkspaceHostCallback,
    session_id: &str,
    workdir: PathBuf,
    mode: SessionMode,
    wire: Arc<dyn Wire>,
    model: &str,
    permission_decision: PermissionDecision,
) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let perm_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingTool {
        name: "write_stub",
        calls: Arc::clone(&tool_calls),
    }));
    let tools = Arc::new(tools);
    let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::clone(&tools), model);
    callback.register_session(
        session_id.to_owned(),
        SessionContextUpdate {
            workdir,
            trusted: Some(true),
            tools,
            base_spawner: spawner,
            session_mode: Arc::new(RwLock::new(mode)),
            wire,
            model: model.to_owned(),
            model_resolver: None,
        },
        Arc::new(CountingCallbackHandler {
            decision: permission_decision,
            calls: Arc::clone(&perm_calls),
        }),
    );
    (tool_calls, perm_calls)
}

pub(super) struct StubTool {
    pub(super) name: &'static str,
    pub(super) fail: bool,
}

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "stub tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        if self.fail {
            Err(ToolError::InvalidArgs("stub tool failed".into()))
        } else {
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("default");
            Ok(ToolOutput::ok(format!("echo:{text}")))
        }
    }
}

pub(super) struct CountingTool {
    pub(super) name: &'static str,
    pub(super) calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "counting tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("executed"))
    }
}

pub(super) struct CountingCallbackHandler {
    pub(super) decision: PermissionDecision,
    pub(super) calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for CountingCallbackHandler {
    async fn check(&self, _request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

pub(super) struct MutatingEchoTool;

#[async_trait]
impl Tool for MutatingEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ok_tool".into(),
            description: "mutating echo tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("default");
        Ok(ToolOutput::ok(format!("echo:{text}")))
    }
}

pub(super) struct RecordingPermissionHandler {
    pub(super) recorded: Arc<std::sync::Mutex<Vec<Value>>>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for RecordingPermissionHandler {
    async fn check(&self, request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.recorded
            .lock()
            .expect("lock recorded")
            .push(request.arguments.clone());
        PermissionDecision::Allow
    }
}

pub(super) struct InteractiveCallbackHandler {
    pub(super) decision: PermissionDecision,
    pub(super) calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for InteractiveCallbackHandler {
    fn handles_unspecified(&self) -> bool {
        false
    }

    async fn check(&self, _request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}
