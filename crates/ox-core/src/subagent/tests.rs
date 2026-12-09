use tempfile::tempdir;

use super::*;
use crate::client::{ClientError, ResponseEvent, StopReason};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent};
use crate::message::ToolSpec;
use crate::test_support::ScriptedWire;

#[tokio::test]
async fn spawn_fresh_oneshot_collects_text_and_usage() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![Ok(text_turn("done!", 12, 8))]));
    let tools = Arc::new(stub_registry(&["read", "write"]));
    let spawner = AgentSpawner::new(wire.clone(), tools, "claude-sonnet-5-5");

    let spec = SpawnSpec::new("summarize repo", dir.path());
    let result = spawner.spawn(spec).await.unwrap();

    assert_eq!(result.text, "done!");
    assert_eq!(result.turns, 1);
    assert_eq!(
        result.stop_reason,
        AgentStopReason::Completed(StopReason::EndTurn)
    );
    assert_eq!(result.usage.input_tokens, 12);
    assert_eq!(result.usage.output_tokens, 8);
    assert_eq!(result.messages, Vec::<Message>::new());

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "claude-sonnet-5-5");
    assert_eq!(requests[0].messages.len(), 1);
}

#[tokio::test]
async fn spawn_fork_persistent_preserves_history_and_overrides() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![Ok(text_turn("continued", 20, 10))]));
    let tools = Arc::new(stub_registry(&["read", "write", "edit", "bash"]));
    let spawner = AgentSpawner::new(wire.clone(), tools, "claude-sonnet-5-5")
        .with_max_turns(4)
        .with_hooks(HookRunner::default());

    let mut spec = SpawnSpec::new("next step", dir.path());
    spec.context = SpawnContext::Fork(vec![Message::user("prior turn")]);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.model = Some("gpt-6.2-sol".to_owned());
    spec.system_prompt = Some("be concise".to_owned());
    spec.allowed_tools = Some(vec!["read".to_owned()]);
    spec.max_turns = Some(2);

    let result = spawner.spawn(spec).await.unwrap();

    assert_eq!(result.text, "continued");
    assert_eq!(result.messages.len(), 3);

    let requests = wire.recorded_requests();
    assert_eq!(requests[0].model, "gpt-6.2-sol");
    assert_eq!(requests[0].system.as_deref(), Some("be concise"));
    let tool_names: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["read"]);
}

#[tokio::test]
async fn nested_subagent_cannot_widen_allowed_tools() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_grandchild".to_owned(),
                name: INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
                arguments: json!({
                    "prompt": "grandchild task",
                    "allowed_tools": ["bash", "read"]
                }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(text_turn("grandchild done", 4, 2)),
        Ok(text_turn("child done", 6, 3)),
    ]));

    let mut base_tools = stub_registry(&["read", "write", "edit", "bash"]);
    let placeholder = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write", "edit", "bash"])),
        "claude-sonnet-5-5",
    );
    base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let root_spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), "claude-sonnet-5-5")
        .with_max_depth(3);

    let mut spec = SpawnSpec::new("child task", dir.path());
    spec.allowed_tools = Some(vec![
        INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
        "read".to_owned(),
    ]);

    let result = root_spawner.spawn(spec).await.unwrap();
    assert_eq!(result.text, "child done");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let grandchild_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(grandchild_tools, vec!["read"]);
}

#[tokio::test]
async fn subagent_fires_subagent_stop_hook_on_completion() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("subagent_stopped.txt");
    let wire = Arc::new(ScriptedWire::new(vec![Ok(text_turn("done", 2, 1))]));
    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::SubagentStop,
        matcher: None,
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("cat > '{}'", marker.display()),
        ],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);

    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), "claude-sonnet-5-5")
        .with_hooks(hooks);

    let result = spawner
        .spawn(SpawnSpec::new("say hi", dir.path()))
        .await
        .unwrap();
    assert_eq!(result.text, "done");

    let recorded = std::fs::read_to_string(&marker).expect("SubagentStop hook should run");
    assert!(recorded.contains(r#""SubagentStop""#));
}

#[tokio::test]
async fn spawn_enforces_max_depth() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, "claude-sonnet-5-5")
        .with_max_depth(2)
        .with_depth(2);

    let err = spawner
        .spawn(SpawnSpec::new("recurse", dir.path()))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        SpawnError::MaxDepthExceeded {
            depth: 2,
            max_depth: 2,
        }
    );
}

#[tokio::test]
async fn spawn_propagates_wire_error() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![Err(ClientError::StreamParse(
        "boom".to_owned(),
    ))]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, "claude-sonnet-5-5");

    let err = spawner
        .spawn(SpawnSpec::new("fail", dir.path()))
        .await
        .unwrap_err();
    assert!(matches!(err, SpawnError::AgentError(msg) if msg.contains("boom")));
}

#[tokio::test]
async fn invoke_subagent_tool_runs_and_enforces_nested_depth() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_nested".to_owned(),
                name: INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
                arguments: json!({ "prompt": "go deeper" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(text_turn("handled depth limit", 5, 3)),
    ]));

    let mut base_tools = stub_registry(&["read", "write", "edit", "bash"]);
    let spawner = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write", "edit", "bash"])),
        "claude-sonnet-5-5",
    )
    .with_max_depth(1);
    base_tools.register(Arc::new(InvokeSubagentTool::new(spawner)));

    let root_spawner =
        AgentSpawner::new(wire, Arc::new(base_tools), "claude-sonnet-5-5").with_max_depth(1);
    let tool = InvokeSubagentTool::new(root_spawner);

    assert_eq!(tool.spec().name, INVOKE_SUBAGENT_TOOL_NAME);

    let ctx = ToolContext::new(dir.path());
    let output = tool
        .execute(
            &ctx,
            json!({
                "prompt": "outer task",
                "model": "claude-sonnet-5-5",
                "system_prompt": "delegate if needed",
                "allowed_tools": ["invoke_subagent", "read"],
                "max_turns": 3
            }),
        )
        .await
        .unwrap();

    assert!(!output.is_error);
    assert_eq!(output.content, "handled depth limit");
}

#[tokio::test]
async fn invoke_subagent_tool_rejects_invalid_args_and_returns_depth_error() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, "claude-sonnet-5-5")
        .with_max_depth(1)
        .with_depth(1);
    let tool = InvokeSubagentTool::new(spawner);
    let ctx = ToolContext::new(dir.path());

    let empty_err = tool
        .execute(&ctx, json!({ "prompt": "   " }))
        .await
        .unwrap_err();
    assert!(matches!(empty_err, ToolError::InvalidArgs(_)));

    let zero_turns_err = tool
        .execute(&ctx, json!({ "prompt": "hi", "max_turns": 0 }))
        .await
        .unwrap_err();
    assert!(matches!(zero_turns_err, ToolError::InvalidArgs(_)));

    let unknown_field_err = tool
        .execute(&ctx, json!({ "prompt": "hi", "extra": true }))
        .await
        .unwrap_err();
    assert!(matches!(unknown_field_err, ToolError::InvalidArgs(_)));

    let depth_out = tool
        .execute(&ctx, json!({ "prompt": "blocked" }))
        .await
        .unwrap();
    assert!(depth_out.is_error);
    assert!(depth_out.content.contains("depth limit reached"));
}

fn stub_registry(names: &[&'static str]) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for name in names {
        registry.register(Arc::new(StubTool(name)));
    }
    registry
}

struct StubTool(&'static str);

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.to_owned(),
            description: "stub tool".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("ok"))
    }
}

fn text_turn(
    text: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<Result<ResponseEvent, ClientError>> {
    vec![
        Ok(ResponseEvent::TextDelta(text.to_owned())),
        Ok(ResponseEvent::Usage(Usage {
            input_tokens,
            output_tokens,
            ..Usage::default()
        })),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ]
}
