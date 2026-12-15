mod compaction;
mod core;
mod hooks;
mod prompt_cache;
mod skills;
mod steering;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::PermissionHandler;
use crate::client::{ClientError, ResponseEvent, StopReason, Usage, Wire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, PermissionDecision};
use crate::message::ToolSpec;
use crate::plugin::{PluginManager, PluginManifest};
use crate::test_support::{
    ScriptedPlugin, ScriptedReply, ScriptedTurn, events_turn, test_manifest,
};
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

fn sh_hook(event: HookEvent, matcher: Option<&str>, script: impl Into<String>) -> HookConfig {
    HookConfig {
        event,
        matchers: matcher.map(str::to_owned).into_iter().collect(),
        command: vec!["sh".into(), "-c".into(), script.into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
}

async fn compactor_plugin(summary: &'static str) -> Arc<PluginManager> {
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", move |_| {
            ScriptedReply::Result(json!({ "summary": summary }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![plugin]))
}

fn high_usage_write_turn(path: &str) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": "hi\n" }),
            thought_signature: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 9_000,
            output_tokens: 500,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}

struct FixedPermissionHandler(PermissionDecision);

#[async_trait]
impl PermissionHandler for FixedPermissionHandler {
    async fn check(
        &self,
        _tool_name: &str,
        _arguments: &Value,
        _reason: Option<&str>,
    ) -> PermissionDecision {
        self.0
    }
}

struct GatedStreamWire {
    turns: Mutex<std::collections::VecDeque<Vec<ResponseEvent>>>,
    requests: Mutex<Vec<crate::client::Request>>,
    hold_first_turn: bool,
    first_chunk_sent: Arc<tokio::sync::Notify>,
}

impl GatedStreamWire {
    fn new(
        turns: Vec<Vec<ResponseEvent>>,
        hold_first_turn: bool,
        first_chunk_sent: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(Vec::new()),
            hold_first_turn,
            first_chunk_sent,
        }
    }

    fn recorded_requests(&self) -> Vec<crate::client::Request> {
        self.requests.lock().expect("lock requests").clone()
    }
}

#[async_trait]
impl Wire for GatedStreamWire {
    async fn stream(
        &self,
        request: crate::client::Request,
    ) -> Result<crate::client::EventStream, ClientError> {
        let turn_idx = {
            let mut requests = self.requests.lock().expect("lock requests");
            requests.push(request);
            requests.len() - 1
        };
        let events = self
            .turns
            .lock()
            .expect("lock turns")
            .pop_front()
            .expect("scripted turn");

        let hold = self.hold_first_turn && turn_idx == 0;
        let notify = Arc::clone(&self.first_chunk_sent);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            for event in events {
                if tx.send(Ok(event)).is_err() {
                    return;
                }
            }
            if hold {
                notify.notify_one();
                std::future::pending::<()>().await;
            }
        });

        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
        )))
    }
}

fn stub_file_tools_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(StubReadTool));
    registry.register(Arc::new(StubWriteTool));
    registry
}

struct StubReadTool;

#[async_trait]
impl Tool for StubReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "stub read".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            deferred: false,
            read_only: true,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("missing path".into()))?;
        let content = std::fs::read_to_string(ctx.resolve_path(path))?;
        let display = json!({ "summary": path });
        Ok(ToolOutput::ok(content).with_display(display))
    }
}

struct StubWriteTool;

#[async_trait]
impl Tool for StubWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "stub write".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
            deferred: false,
            read_only: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("missing path".into()))?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("missing content".into()))?;
        std::fs::write(ctx.resolve_path(path), content)?;
        let display = json!({ "summary": path });
        Ok(ToolOutput::ok(format!("Wrote {path}")).with_display(display))
    }
}
