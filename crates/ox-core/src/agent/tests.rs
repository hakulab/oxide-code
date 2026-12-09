mod compaction;
mod core;
mod hooks;
mod session;
mod skills;
mod steering;

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Agent, AgentConfig, PermissionHandler};
use crate::client::{ClientError, ResponseEvent, StopReason, Wire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, PermissionDecision};
use crate::message::{Message, ToolSpec};
use crate::session::SessionStore;
use crate::test_support::ScriptedWire;
use crate::tools::{Tool, ToolContext, ToolDisplay, ToolError, ToolOutput, ToolRegistry};

fn scripted_wire(turns: Vec<Vec<Result<ResponseEvent, ClientError>>>) -> Arc<ScriptedWire> {
    Arc::new(ScriptedWire::new(turns.into_iter().map(Ok).collect()))
}

fn text_turn(text: &str) -> Vec<Result<ResponseEvent, ClientError>> {
    vec![
        Ok(ResponseEvent::TextDelta(text.into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ]
}

fn tool_turn(id: &str, name: &str, arguments: Value) -> Vec<Result<ResponseEvent, ClientError>> {
    vec![
        Ok(ResponseEvent::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            thought_signature: None,
        }),
        Ok(ResponseEvent::Done(StopReason::ToolUse)),
    ]
}

struct AgentTestBuilder<'a> {
    cwd: &'a Path,
    wire: Option<Arc<dyn Wire>>,
    tools: Option<Arc<ToolRegistry>>,
    config: AgentConfig,
}

impl<'a> AgentTestBuilder<'a> {
    fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            wire: None,
            tools: None,
            config: AgentConfig::new("mock-model"),
        }
    }

    fn wire(mut self, wire: Arc<dyn Wire>) -> Self {
        self.wire = Some(wire);
        self
    }

    fn stub_file_tools(self) -> Self {
        self.tools(stub_file_tools_registry())
    }

    fn tools(self, tools: ToolRegistry) -> Self {
        self.tools_arc(Arc::new(tools))
    }

    fn tools_arc(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = Some(tools);
        self
    }

    fn config(mut self, config: AgentConfig) -> Self {
        self.config = config;
        self
    }

    fn model(mut self, model: impl Into<String>) -> Self {
        self.config.model = model.into();
        self
    }

    fn max_turns(mut self, max_turns: usize) -> Self {
        self.config.max_turns = max_turns;
        self
    }

    fn system(mut self, system: impl Into<String>) -> Self {
        self.config.system = Some(system.into());
        self
    }

    fn build(self) -> Agent {
        Agent::new(
            self.wire
                .unwrap_or_else(|| Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>),
            self.tools.unwrap_or_else(|| Arc::new(ToolRegistry::new())),
            ToolContext::new(self.cwd),
            self.config,
        )
    }
}

fn empty_agent(cwd: &Path) -> Agent {
    AgentTestBuilder::new(cwd).build()
}

fn seeded_session_store(
    session_id: &str,
    title: &str,
    messages: &[Message],
    compaction: Option<(i64, &str)>,
) -> Arc<Mutex<SessionStore>> {
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session(session_id, title, "mock-model", "/work")
            .unwrap();
        for message in messages {
            guard.append_message(session_id, message).unwrap();
        }
        if let Some((up_to_seq, summary)) = compaction {
            guard
                .record_compaction(session_id, up_to_seq, summary, "manual")
                .unwrap();
        }
    }
    store
}

fn sh_hook(event: HookEvent, matcher: Option<&str>, script: impl Into<String>) -> HookConfig {
    HookConfig {
        event,
        matcher: matcher.map(str::to_owned),
        command: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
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
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("missing path".into()))?;
        let content = std::fs::read_to_string(ctx.resolve_path(path))?;
        let display = ToolDisplay::default().with_summary(path);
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
        let display = ToolDisplay::default().with_summary(path);
        Ok(ToolOutput::ok(format!("Wrote {path}")).with_display(display))
    }
}
