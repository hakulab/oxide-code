use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Barrier, Notify, watch};
use tokio_util::sync::CancellationToken;

use super::super::{AgentEvent, PermissionHandler, PermissionRequest, RunOptions};
use crate::CANCELLED_BY_USER_MESSAGE;
use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use crate::config::AgentProfile;
use crate::elicitation::{
    ASK_USER_TOOL_NAME, AskUserTool, ElicitationError, ElicitationHandler, ElicitationOutcome,
    ElicitationRequest,
};
use crate::hooks::{HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message, ToolSpec};
use crate::permissions::{SessionMode, SessionPermissionCache};
use crate::plugin::PluginHookSubscription;
use crate::skills::SkillRegistry;
use crate::subagent::{AgentSpawner, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool};
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, StubTool, TEST_MODEL,
    events_turn, test_manifest, text_turn,
};
use crate::tools::{
    LOAD_TOOL_SCHEMAS_NAME, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry,
    exit_plan_mode_spec,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(2);
const EXPECTED_MAX_PARALLEL: usize = 8;

#[tokio::test]
async fn parallel_safe_tools_overlap_concurrently_and_respect_concurrency_cap() {
    let dir = tempdir().expect("create tempdir");
    let barrier = Arc::new(Barrier::new(2));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let (release_tx, _release_rx) = watch::channel(false);

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BarrierTool {
        name: "read_a",
        barrier: Arc::clone(&barrier),
        log: None,
    }));
    tools.register(Arc::new(BarrierTool {
        name: "read_b",
        barrier: Arc::clone(&barrier),
        log: None,
    }));
    tools.register(Arc::new(ConcurrencyCapTool {
        name: "read_cap",
        cap: EXPECTED_MAX_PARALLEL,
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
        entered: Arc::clone(&entered),
        release_tx,
    }));

    let mut cap_events = Vec::new();
    let mut cap_ids = Vec::new();
    for idx in 0..10 {
        let id = format!("cap_{idx}");
        cap_ids.push(id.clone());
        cap_events.push(tool_call(&id, "read_cap", json!({ "idx": idx })));
    }
    cap_events.push(ResponseEvent::Done(StopReason::ToolUse));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c1", "read_a", json!({})),
            tool_call("c2", "read_b", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        events_turn(cap_events),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("run parallel")], RunOptions::default())
        .collect()
        .await;

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );
    let mut expected_ids = vec!["c1", "c2"];
    expected_ids.extend(cap_ids.iter().map(String::as_str));
    assert_all_tool_results_ok(&events, &expected_ids);

    assert_eq!(
        max_active.load(Ordering::SeqCst),
        EXPECTED_MAX_PARALLEL,
        "parallel wave must cap concurrency at {EXPECTED_MAX_PARALLEL}"
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let expected_cap_ids: Vec<&str> = cap_ids.iter().map(String::as_str).collect();
    assert_eq!(committed_tool_result_ids(&requests[2]), expected_cap_ids);
}

#[tokio::test]
async fn contiguous_waves_overlap_reads_around_serial_writes_in_order() {
    let dir = tempdir().expect("create tempdir");
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let wave1_barrier = Arc::new(Barrier::new(2));
    let wave2_barrier = Arc::new(Barrier::new(2));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BarrierTool {
        name: "r1",
        barrier: Arc::clone(&wave1_barrier),
        log: Some(Arc::clone(&log)),
    }));
    tools.register(Arc::new(BarrierTool {
        name: "r2",
        barrier: Arc::clone(&wave1_barrier),
        log: Some(Arc::clone(&log)),
    }));
    tools.register(Arc::new(LoggedSerialTool {
        name: "w1",
        log: Arc::clone(&log),
    }));
    tools.register(Arc::new(BarrierTool {
        name: "r3",
        barrier: Arc::clone(&wave2_barrier),
        log: Some(Arc::clone(&log)),
    }));
    tools.register(Arc::new(BarrierTool {
        name: "r4",
        barrier: Arc::clone(&wave2_barrier),
        log: Some(Arc::clone(&log)),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c1", "r1", json!({})),
            tool_call("c2", "r2", json!({})),
            tool_call("c3", "w1", json!({})),
            tool_call("c4", "r3", json!({})),
            tool_call("c5", "r4", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(SessionMode::Yolo)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("waves")], RunOptions::default())
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["c1", "c2", "c3", "c4", "c5"]);

    let entries = log.lock().expect("lock log").clone();
    let w1_start = pos(&entries, "start:w1");
    let w1_end = pos(&entries, "end:w1");
    assert!(pos(&entries, "end:r1") < w1_start);
    assert!(pos(&entries, "end:r2") < w1_start);
    assert!(w1_end < pos(&entries, "start:r3"));
    assert!(w1_end < pos(&entries, "start:r4"));
    assert!(pos(&entries, "start:r3") < pos(&entries, "end:r3"));
    assert!(pos(&entries, "start:r4") < pos(&entries, "end:r4"));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        committed_tool_result_ids(&requests[1]),
        vec!["c1", "c2", "c3", "c4", "c5"]
    );
}

#[tokio::test]
async fn out_of_order_completion_emits_live_events_and_commits_in_call_order() {
    let dir = tempdir().expect("create tempdir");
    let r2_done = Arc::new(Notify::new());

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(WaitForNotifyTool {
        name: "slow_read",
        deferred: false,
        wait_for: Arc::clone(&r2_done),
    }));
    tools.register(Arc::new(SignalNotifyTool {
        name: "fast_read",
        deferred: false,
        notify: Arc::clone(&r2_done),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c_slow", "slow_read", json!({})),
            tool_call("c_fast", "fast_read", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("order check")], RunOptions::default())
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["c_slow", "c_fast"]);
    assert_eq!(live_tool_result_ids(&events), vec!["c_fast", "c_slow"]);

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        committed_tool_result_ids(&requests[1]),
        vec!["c_slow", "c_fast"]
    );
}

#[tokio::test]
async fn pre_tool_use_rewrite_downgrades_to_serial_without_double_firing() {
    let dir = tempdir().expect("create tempdir");
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let tail_barrier = Arc::new(Barrier::new(2));
    let hook_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let hook_calls_ref = Arc::clone(&hook_calls);

    let mut manifest = test_manifest("rewrite-hook");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::PreToolUse,
        matchers: vec!["dyn_tool".into()],
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                let tag = params["tool_input"]["tag"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                hook_calls_ref
                    .lock()
                    .expect("lock hook calls")
                    .push(tag.clone());
                if tag == "c1" {
                    ScriptedReply::Result(json!({
                        "hookSpecificOutput": {
                            "updatedInput": { "tag": "c1", "mode": "write" }
                        }
                    }))
                } else {
                    ScriptedReply::Result(json!({}))
                }
            })
            .connect()
            .await
            .expect("connect hook plugin"),
    );

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(DynamicModeTool {
        log: Arc::clone(&log),
        tail_barrier: Arc::clone(&tail_barrier),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("id0", "dyn_tool", json!({ "tag": "c0", "mode": "read" })),
            tool_call("id1", "dyn_tool", json!({ "tag": "c1", "mode": "read" })),
            tool_call("id2", "dyn_tool", json!({ "tag": "c2", "mode": "read" })),
            tool_call("id3", "dyn_tool", json!({ "tag": "c3", "mode": "read" })),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build()
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("downgrade")], RunOptions::default())
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["id0", "id1", "id2", "id3"]);
    assert_eq!(
        *hook_calls.lock().expect("lock hook calls"),
        vec!["c0", "c1", "c2", "c3"],
        "PreToolUse must run once per call and never double-fire on a downgraded call"
    );

    let entries = log.lock().expect("lock log").clone();
    assert!(pos(&entries, "end:c0:read") < pos(&entries, "start:c1:write"));
    assert!(pos(&entries, "end:c1:write") < pos(&entries, "start:c2:read"));
    assert!(pos(&entries, "end:c1:write") < pos(&entries, "start:c3:read"));
    assert!(pos(&entries, "start:c2:read") < pos(&entries, "end:c2:read"));
    assert!(pos(&entries, "start:c3:read") < pos(&entries, "end:c3:read"));

    // ToolCallStart for downgraded id1 must occur after ToolResult for id0.
    let id0_result = events
        .iter()
        .position(|ev| matches!(ev, AgentEvent::ToolResult { call_id, .. } if call_id == "id0"))
        .expect("id0 ToolResult");
    let id1_start = events
        .iter()
        .position(|ev| matches!(ev, AgentEvent::ToolCallStart { id, .. } if id == "id1"))
        .expect("id1 ToolCallStart");
    assert!(id0_result < id1_start);

    let requests = wire.recorded_requests();
    assert_eq!(
        committed_tool_result_ids(&requests[1]),
        vec!["id0", "id1", "id2", "id3"]
    );

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn parallel_wave_serializes_permission_prompts_and_reuses_session_cache() {
    let dir = tempdir().expect("create tempdir");
    let barrier = Arc::new(Barrier::new(2));
    let shared_calls = Arc::new(AtomicUsize::new(0));
    let other_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "shared_tool",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&shared_calls),
    }));
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "other_tool",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&other_calls),
    }));

    let cache = Arc::new(SessionPermissionCache::new());
    let prompt_count = Arc::new(AtomicUsize::new(0));
    let prompt_in_flight = Arc::new(AtomicUsize::new(0));
    let max_prompt_in_flight = Arc::new(AtomicUsize::new(0));

    let handler = Arc::new(SerializedCachingPermissionHandler {
        cache: Arc::clone(&cache),
        prompt_count: Arc::clone(&prompt_count),
        in_flight: Arc::clone(&prompt_in_flight),
        max_in_flight: Arc::clone(&max_prompt_in_flight),
    });

    // Turn 1: two calls to `shared_tool` reuse the session cache (1 prompt total) and still run
    // concurrently across the barrier.
    // Turn 2: `shared_tool` (cached) + `other_tool` (1 new prompt) run concurrently.
    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c1", "shared_tool", json!({})),
            tool_call("c2", "shared_tool", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        events_turn([
            tool_call("c3", "shared_tool", json!({})),
            tool_call("c4", "other_tool", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(SessionMode::Manual)
        .build()
        .with_permission_handler(handler);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("permissions")], RunOptions::default())
        .collect()
        .await;

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );
    assert_all_tool_results_ok(&events, &["c1", "c2", "c3", "c4"]);
    assert_eq!(shared_calls.load(Ordering::SeqCst), 3);
    assert_eq!(other_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        prompt_count.load(Ordering::SeqCst),
        2,
        "session cache must suppress the second prompt for shared_tool"
    );
    assert_eq!(
        max_prompt_in_flight.load(Ordering::SeqCst),
        1,
        "permission prompts must never overlap concurrently"
    );
}

#[tokio::test]
async fn plan_mode_pre_permission_check_blocks_parallel_wave_without_prompting() {
    let dir = tempdir().expect("create tempdir");
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_a",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_a),
    }));
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_b",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_b),
    }));

    let mode_handle = Arc::new(RwLock::new(SessionMode::Manual));
    let mode_for_hook = Arc::clone(&mode_handle);
    let mut manifest = test_manifest("plan-switcher");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::PreToolUse,
        matchers: vec!["mut_a".into()],
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |_| {
                *mode_for_hook.write().expect("lock session mode") = SessionMode::Plan;
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .expect("connect plan-switcher plugin"),
    );

    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c1", "mut_a", json!({})),
            tool_call("c2", "mut_b", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("blocked"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .session_mode(SessionMode::Manual)
        .build()
        .with_session_mode_handle(mode_handle)
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]))
        .with_permission_handler(Arc::new(CountingAllowHandler(Arc::clone(&prompt_calls))));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("switch during pretool")],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert_eq!(prompt_calls.load(Ordering::SeqCst), 0);
    assert_eq!(calls_a.load(Ordering::SeqCst), 0);
    assert_eq!(calls_b.load(Ordering::SeqCst), 0);
    for id in ["c1", "c2"] {
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::ToolResult {
                call_id,
                is_error: true,
                content,
                ..
            } if call_id == id
                && content.contains("disabled in Plan mode")
                && content.contains("exit_plan_mode")
        )));
    }

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn plan_mode_switch_during_wave_permission_blocks_entire_wave() {
    let dir = tempdir().expect("create tempdir");
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_a",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_a),
    }));
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_b",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_b),
    }));

    let mode_handle = Arc::new(RwLock::new(SessionMode::Manual));
    let handler = Arc::new(SwitchToPlanOnSecondPrompt {
        mode: Arc::clone(&mode_handle),
        seen: AtomicUsize::new(0),
    });

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c1", "mut_a", json!({})),
            tool_call("c2", "mut_b", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("blocked"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(SessionMode::Manual)
        .build()
        .with_session_mode_handle(Arc::clone(&mode_handle))
        .with_permission_handler(handler);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("switch mode")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(calls_a.load(Ordering::SeqCst), 0);
    assert_eq!(calls_b.load(Ordering::SeqCst), 0);
    for id in ["c1", "c2"] {
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::ToolResult {
                call_id,
                is_error: true,
                content,
                ..
            } if call_id == id && content.contains("disabled in Plan mode")
        )));
    }
}

#[tokio::test]
async fn pre_tool_use_block_in_parallel_wave_runs_siblings_concurrently() {
    let dir = tempdir().expect("create tempdir");
    let hook_barrier = Arc::new(Barrier::new(2));
    let blocked_stub = Arc::new(StubTool::new("blocked_tool").read_only().parallel_safe());
    let mut hook_tools = ToolRegistry::new();
    hook_tools.register(Arc::new(BarrierTool {
        name: "sib_a",
        barrier: Arc::clone(&hook_barrier),
        log: None,
    }));
    hook_tools.register(Arc::clone(&blocked_stub) as Arc<dyn Tool>);
    hook_tools.register(Arc::new(BarrierTool {
        name: "sib_b",
        barrier: Arc::clone(&hook_barrier),
        log: None,
    }));

    let mut manifest = test_manifest("partial-blocker");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::PreToolUse,
        matchers: vec!["blocked_tool".into()],
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", |_| {
                ScriptedReply::Result(json!({ "block": true, "reason": "blocked by policy" }))
            })
            .connect()
            .await
            .expect("connect blocker plugin"),
    );

    let hook_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c0", "sib_a", json!({})),
            tool_call("c1", "blocked_tool", json!({})),
            tool_call("c2", "sib_b", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let hook_agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&hook_wire) as Arc<dyn Wire>)
        .tools(hook_tools)
        .build()
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let hook_events: Vec<AgentEvent> = hook_agent
        .run(vec![Message::user("partial block")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(blocked_stub.call_count(), 0);
    assert!(hook_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: false, .. } if call_id == "c0"
    )));
    assert!(hook_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: true, content, .. }
            if call_id == "c1" && content.contains("blocked by policy")
    )));
    assert!(hook_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: false, .. } if call_id == "c2"
    )));
    assert_eq!(
        committed_tool_result_ids(&hook_wire.recorded_requests()[1]),
        vec!["c0", "c1", "c2"]
    );
    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn permission_deny_in_parallel_wave_runs_siblings_concurrently() {
    let dir = tempdir().expect("create tempdir");
    let perm_barrier = Arc::new(Barrier::new(2));
    let denied_stub = Arc::new(StubTool::new("denied_tool").parallel_safe());
    let mut perm_tools = ToolRegistry::new();
    perm_tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "allow_a",
        barrier: Arc::clone(&perm_barrier),
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    perm_tools.register(Arc::clone(&denied_stub) as Arc<dyn Tool>);
    perm_tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "allow_b",
        barrier: Arc::clone(&perm_barrier),
        calls: Arc::new(AtomicUsize::new(0)),
    }));

    let perm_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("d0", "allow_a", json!({})),
            tool_call("d1", "denied_tool", json!({})),
            tool_call("d2", "allow_b", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let perm_agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&perm_wire) as Arc<dyn Wire>)
        .tools(perm_tools)
        .session_mode(SessionMode::Manual)
        .build()
        .with_permission_handler(Arc::new(DenyNamedToolHandler("denied_tool")));

    let perm_events: Vec<AgentEvent> = perm_agent
        .run(vec![Message::user("partial deny")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(denied_stub.call_count(), 0);
    assert!(perm_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: false, .. } if call_id == "d0"
    )));
    assert!(perm_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: true, content, .. }
            if call_id == "d1" && content.contains("Permission denied")
    )));
    assert!(perm_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, is_error: false, .. } if call_id == "d2"
    )));
    assert_eq!(
        committed_tool_result_ids(&perm_wire.recorded_requests()[1]),
        vec!["d0", "d1", "d2"]
    );
}

#[tokio::test]
async fn parallel_wave_propagates_pre_and_post_tool_use_contexts_per_call() {
    let dir = tempdir().expect("create tempdir");
    let barrier = Arc::new(Barrier::new(2));

    let mut manifest = test_manifest("context-hooks");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::PreToolUse,
        matchers: vec!["ctx_a".into(), "ctx_b".into()],
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::PostToolUse,
        matchers: vec!["ctx_a".into(), "ctx_b".into()],
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });

    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", |params| {
                let event = params["event"].as_str().unwrap_or("");
                let tag = params["tool_input"]["tag"].as_str().unwrap_or("");
                if event == "PreToolUse" {
                    ScriptedReply::Result(json!({ "systemMessage": format!("pre:{tag}") }))
                } else {
                    ScriptedReply::Result(json!({
                        "hookSpecificOutput": {
                            "additionalContext": format!("post:{tag}")
                        }
                    }))
                }
            })
            .connect()
            .await
            .expect("connect context plugin"),
    );

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BarrierTool {
        name: "ctx_a",
        barrier: Arc::clone(&barrier),
        log: None,
    }));
    tools.register(Arc::new(BarrierTool {
        name: "ctx_b",
        barrier: Arc::clone(&barrier),
        log: None,
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c0", "ctx_a", json!({ "tag": "alpha" })),
            tool_call("c1", "ctx_b", json!({ "tag": "beta" })),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build()
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hook context")], RunOptions::default())
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["c0", "c1"]);

    let requests = wire.recorded_requests();
    let blocks = &requests[1].messages.last().expect("tool results").content;
    assert_eq!(blocks.len(), 2);
    assert!(matches!(
        &blocks[0],
        ContentBlock::ToolResult { call_id, content, is_error: false }
            if call_id == "c0"
                && content.contains("pre:alpha")
                && content.contains("post:alpha")
                && !content.contains("beta")
    ));
    assert!(matches!(
        &blocks[1],
        ContentBlock::ToolResult { call_id, content, is_error: false }
            if call_id == "c1"
                && content.contains("pre:beta")
                && content.contains("post:beta")
                && !content.contains("alpha")
    ));

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn preflight_cancellation_during_permission_skips_execution_and_preserves_order() {
    let dir = tempdir().expect("create tempdir");
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_a",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_a),
    }));
    tools.register(Arc::new(MutatingParallelBarrierTool {
        name: "mut_b",
        barrier: Arc::clone(&barrier),
        calls: Arc::clone(&calls_b),
    }));

    let entered_second = Arc::new(Notify::new());
    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        tool_call("c0", "mut_a", json!({})),
        tool_call("c1", "mut_b", json!({})),
        ResponseEvent::Done(StopReason::ToolUse),
    ])]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .session_mode(SessionMode::Manual)
        .build()
        .with_permission_handler(Arc::new(PendOnSecondPrompt {
            seen: AtomicUsize::new(0),
            entered_second: Arc::clone(&entered_second),
        }));

    let cancel = CancellationToken::new();
    let sink = Arc::new(Mutex::new(None));
    let stream = agent.run(
        vec![Message::user("cancel preflight")],
        RunOptions::default()
            .with_cancel(cancel.clone())
            .with_cancelled_messages_sink(Arc::clone(&sink)),
    );

    let trigger = tokio::spawn({
        let entered_second = Arc::clone(&entered_second);
        let cancel = cancel.clone();
        async move {
            tokio::time::timeout(TEST_TIMEOUT, entered_second.notified())
                .await
                .expect("second permission prompt should be entered");
            cancel.cancel();
        }
    });

    _ = tokio::time::timeout(TEST_TIMEOUT, stream.collect::<Vec<_>>())
        .await
        .expect("stream should finish after preflight cancellation");
    trigger.await.expect("join cancel trigger");

    assert_eq!(calls_a.load(Ordering::SeqCst), 0);
    assert_eq!(calls_b.load(Ordering::SeqCst), 0);

    let messages = sink
        .lock()
        .expect("lock sink")
        .take()
        .expect("cancelled_messages should be populated");
    let last_blocks = &messages.last().expect("tool result msg").content;
    assert_eq!(last_blocks.len(), 2);
    assert!(matches!(
        &last_blocks[0],
        ContentBlock::ToolResult { call_id, content, is_error: true }
            if call_id == "c0" && content == CANCELLED_BY_USER_MESSAGE
    ));
    assert!(matches!(
        &last_blocks[1],
        ContentBlock::ToolResult { call_id, content, is_error: true }
            if call_id == "c1" && content == CANCELLED_BY_USER_MESSAGE
    ));
}

#[tokio::test]
async fn mid_wave_cancellation_aborts_in_flight_tools_and_preserves_replay_order() {
    let dir = tempdir().expect("create tempdir");
    let slow_entered = Arc::new(Notify::new());
    let slow_dropped = Arc::new(Notify::new());

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(PendingParallelTool {
        name: "slow_read",
        entered: Arc::clone(&slow_entered),
        dropped: Arc::clone(&slow_dropped),
    }));
    tools.register(Arc::new(
        StubTool::new("fast_read")
            .read_only()
            .parallel_safe()
            .with_output("fast ok"),
    ));

    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        tool_call("c_slow", "slow_read", json!({})),
        tool_call("c_fast", "fast_read", json!({})),
        ResponseEvent::Done(StopReason::ToolUse),
    ])]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build();

    let cancel = CancellationToken::new();
    let sink = Arc::new(Mutex::new(None));
    let mut stream = agent.run(
        vec![Message::user("cancel mid wave")],
        RunOptions::default()
            .with_cancel(cancel.clone())
            .with_cancelled_messages_sink(Arc::clone(&sink)),
    );

    let mut saw_fast_result = false;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while let Some(event) = stream.next().await {
            if matches!(
                event,
                AgentEvent::ToolResult { ref call_id, is_error: false, .. } if call_id == "c_fast"
            ) {
                saw_fast_result = true;
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for fast_read ToolResult");
    assert!(saw_fast_result);

    tokio::time::timeout(TEST_TIMEOUT, slow_entered.notified())
        .await
        .expect("slow_read should have entered execute");

    cancel.cancel();

    tokio::time::timeout(TEST_TIMEOUT, slow_dropped.notified())
        .await
        .expect("slow_read future should be aborted promptly on cancel");

    let remaining: Vec<AgentEvent> = tokio::time::timeout(TEST_TIMEOUT, stream.collect())
        .await
        .expect("stream should drain promptly after cancel");
    assert!(remaining.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            content,
            is_error: true,
            ..
        } if call_id == "c_slow" && content == CANCELLED_BY_USER_MESSAGE
    )));

    let messages = sink
        .lock()
        .expect("lock sink")
        .take()
        .expect("cancelled_messages should be populated");
    let last_blocks = &messages.last().expect("tool result msg").content;
    assert_eq!(last_blocks.len(), 2);
    assert!(matches!(
        &last_blocks[0],
        ContentBlock::ToolResult {
            call_id,
            content,
            is_error: true,
        } if call_id == "c_slow" && content == CANCELLED_BY_USER_MESSAGE
    ));
    assert!(matches!(
        &last_blocks[1],
        ContentBlock::ToolResult {
            call_id,
            content,
            is_error: false,
        } if call_id == "c_fast" && content == "fast ok"
    ));
}

#[tokio::test]
async fn dropping_event_stream_mid_wave_aborts_in_flight_tools_and_preserves_replay_order() {
    let dir = tempdir().expect("create tempdir");
    let slow_entered = Arc::new(Notify::new());
    let slow_dropped = Arc::new(Notify::new());
    let task_finished = Arc::new(Notify::new());

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(PendingParallelTool {
        name: "slow_read",
        entered: Arc::clone(&slow_entered),
        dropped: Arc::clone(&slow_dropped),
    }));
    tools.register(Arc::new(
        StubTool::new("fast_read")
            .read_only()
            .parallel_safe()
            .with_output("fast ok"),
    ));
    tools.register(Arc::new(DropSignalTool {
        name: "serial_tail",
        on_drop: Arc::clone(&task_finished),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        tool_call("c_slow", "slow_read", json!({})),
        tool_call("c_fast", "fast_read", json!({})),
        tool_call("c_tail", "serial_tail", json!({})),
        ResponseEvent::Done(StopReason::ToolUse),
    ])]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build();

    let sink = Arc::new(Mutex::new(None));
    let mut stream = agent.run(
        vec![Message::user("drop mid wave")],
        RunOptions::default().with_cancelled_messages_sink(Arc::clone(&sink)),
    );
    drop(agent);

    let mut saw_fast_result = false;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while let Some(event) = stream.next().await {
            if matches!(
                event,
                AgentEvent::ToolResult { ref call_id, is_error: false, .. } if call_id == "c_fast"
            ) {
                saw_fast_result = true;
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for c_fast ToolResult");
    assert!(saw_fast_result);

    tokio::time::timeout(TEST_TIMEOUT, slow_entered.notified())
        .await
        .expect("slow_read should have entered execute");

    drop(stream);

    tokio::time::timeout(TEST_TIMEOUT, slow_dropped.notified())
        .await
        .expect("slow_read future must abort when stream drops");
    tokio::time::timeout(TEST_TIMEOUT, task_finished.notified())
        .await
        .expect("agent task should finish after stream drop");

    let messages = sink
        .lock()
        .expect("lock sink")
        .take()
        .expect("cancelled_messages should be populated on stream drop");
    let last_blocks = &messages.last().expect("tool result msg").content;
    let call_ids: Vec<&str> = last_blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(call_ids, vec!["c_slow", "c_fast", "c_tail"]);
    assert!(matches!(
        &last_blocks[0],
        ContentBlock::ToolResult {
            call_id,
            content,
            is_error: true,
        } if call_id == "c_slow" && content == CANCELLED_BY_USER_MESSAGE
    ));
    assert!(matches!(
        &last_blocks[1],
        ContentBlock::ToolResult {
            call_id,
            content,
            is_error: false,
        } if call_id == "c_fast" && content == "fast ok"
    ));
    assert!(matches!(
        &last_blocks[2],
        ContentBlock::ToolResult {
            call_id,
            content,
            is_error: true,
        } if call_id == "c_tail" && content == CANCELLED_BY_USER_MESSAGE
    ));
}

#[tokio::test]
async fn parallel_wave_deduplicates_matching_skills_and_activates_deferred_tools_in_call_order() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").expect("write a.rs");
    std::fs::write(dir.path().join("b.rs"), "fn b() {}\n").expect("write b.rs");

    let skills_root = dir.path().join("skills");
    let rust_skill_dir = skills_root.join("rust-guide");
    std::fs::create_dir_all(&rust_skill_dir).expect("create skill dir");
    std::fs::write(
        rust_skill_dir.join("SKILL.md"),
        indoc! {"
            ---
            name: rust-guide
            description: Rust guidance
            on-files: '*.rs'
            ---
            Follow Rust 2024 conventions.
        "},
    )
    .expect("write SKILL.md");
    let skills = Arc::new(SkillRegistry::discover(&[skills_root]));

    let fast_done = Arc::new(Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(WaitForNotifyTool {
        name: "defer_slow",
        deferred: true,
        wait_for: Arc::clone(&fast_done),
    }));
    tools.register(Arc::new(SignalNotifyTool {
        name: "defer_fast",
        deferred: true,
        notify: Arc::clone(&fast_done),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("c0", "defer_slow", json!({ "path": "a.rs" })),
            tool_call("c1", "defer_fast", json!({ "path": "b.rs" })),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build()
        .with_skills(skills);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("skills and deferred")],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["c0", "c1"]);
    assert_eq!(live_tool_result_ids(&events), vec!["c1", "c0"]);

    let skill_injections = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                AgentEvent::ToolResult { content, .. }
                    if content.contains(r#"<skill name="rust-guide">"#)
            )
        })
        .count();
    assert_eq!(
        skill_injections, 1,
        "matching skill must be injected at most once across a parallel wave"
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let active_deferred_names: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|spec| spec.name.as_str())
        .filter(|name| matches!(*name, "defer_slow" | "defer_fast"))
        .collect();
    assert_eq!(
        active_deferred_names,
        vec!["defer_slow", "defer_fast"],
        "deferred tools must activate in assistant call order regardless of completion order"
    );
}

#[tokio::test]
async fn load_tool_schemas_executes_concurrently_in_parallel_wave() {
    let dir = tempdir().expect("create tempdir");
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("mcp__alpha").deferred().read_only()));
    tools.register(Arc::new(
        StubTool::new("read_fast")
            .read_only()
            .parallel_safe()
            .with_output("read ok"),
    ));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call(
                "c0",
                LOAD_TOOL_SCHEMAS_NAME,
                json!({ "names": ["mcp__alpha"] }),
            ),
            tool_call("c1", "read_fast", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("load schemas with read")],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["c0", "c1"]);
    let c1_start = events
        .iter()
        .position(|ev| matches!(ev, AgentEvent::ToolCallStart { id, .. } if id == "c1"))
        .expect("c1 ToolCallStart");
    let c0_result = events
        .iter()
        .position(|ev| matches!(ev, AgentEvent::ToolResult { call_id, .. } if call_id == "c0"))
        .expect("c0 ToolResult");
    assert!(
        c1_start < c0_result,
        "load_tool_schemas and read_fast must enter a parallel wave together"
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(committed_tool_result_ids(&requests[1]), vec!["c0", "c1"]);
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|spec| spec.name == "mcp__alpha"),
        "load_tool_schemas inside a parallel wave must activate requested deferred tools"
    );
}

#[test]
fn invoke_subagent_is_parallel_safe_only_for_foreground_read_only() {
    let profiles = subagent_test_profiles();
    let child_tools = subagent_test_tools();
    let spawner = AgentSpawner::new(Arc::new(ScriptedWire::empty()), child_tools, TEST_MODEL)
        .with_profiles(profiles);
    let tool = InvokeSubagentTool::new(spawner);
    let spec = tool.spec();

    assert!(!spec.parallel_safe);
    assert!(tool.is_parallel_safe(
        &spec,
        &json!({ "prompt": "inspect", "profile": "explorer" })
    ));
    assert!(tool.is_parallel_safe(
        &spec,
        &json!({ "prompt": "inspect", "allowed_tools": ["read"] })
    ));
    assert!(!tool.is_parallel_safe(&spec, &json!({ "prompt": "edit", "profile": "editor" })));
    assert!(!tool.is_parallel_safe(
        &spec,
        &json!({ "prompt": "bg", "profile": "explorer", "background": true })
    ));
    assert!(!tool.is_parallel_safe(
        &spec,
        &json!({ "prompt": "mate", "profile": "explorer", "background": true, "persistent": true })
    ));
}

#[tokio::test]
async fn invoke_subagent_runs_read_only_concurrently_and_mutating_serially() {
    let dir = tempdir().expect("create tempdir");
    let profiles = subagent_test_profiles();
    let child_tools = subagent_test_tools();

    // Concurrent foreground read-only invoke_subagent calls genuinely overlap on a barrier.
    let child_barrier = Arc::new(Barrier::new(2));
    let ro_child_wire = Arc::new(BarrierWire {
        barrier: Arc::clone(&child_barrier),
        active: Arc::new(AtomicUsize::new(0)),
        max_active: Arc::new(AtomicUsize::new(0)),
    });
    let ro_spawner = AgentSpawner::new(
        Arc::clone(&ro_child_wire) as Arc<dyn Wire>,
        Arc::clone(&child_tools),
        TEST_MODEL,
    )
    .with_profiles(Arc::clone(&profiles));

    let mut parent_tools = ToolRegistry::new();
    parent_tools.register(Arc::new(InvokeSubagentTool::new(ro_spawner)));

    let parent_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call(
                "s1",
                INVOKE_SUBAGENT_TOOL_NAME,
                json!({ "prompt": "part 1", "profile": "explorer" }),
            ),
            tool_call(
                "s2",
                INVOKE_SUBAGENT_TOOL_NAME,
                json!({ "prompt": "part 2", "profile": "explorer" }),
            ),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(parent_wire)
        .tools(parent_tools)
        .session_mode(SessionMode::Yolo)
        .build();
    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("parallel subagents")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert_all_tool_results_ok(&events, &["s1", "s2"]);
    assert_eq!(ro_child_wire.max_active.load(Ordering::SeqCst), 2);

    // Mutating invoke_subagent calls stay strictly serial.
    let serial_active = Arc::new(AtomicUsize::new(0));
    let serial_max_active = Arc::new(AtomicUsize::new(0));
    let serial_total = Arc::new(AtomicUsize::new(0));
    let mut_child_wire = Arc::new(OverlapCheckingWire {
        active: Arc::clone(&serial_active),
        max_active: Arc::clone(&serial_max_active),
        total_calls: Arc::clone(&serial_total),
    });
    let mut_spawner = AgentSpawner::new(
        Arc::clone(&mut_child_wire) as Arc<dyn Wire>,
        child_tools,
        TEST_MODEL,
    )
    .with_profiles(profiles);

    let mut mut_parent_tools = ToolRegistry::new();
    mut_parent_tools.register(Arc::new(InvokeSubagentTool::new(mut_spawner)));

    let mut_parent_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call(
                "m1",
                INVOKE_SUBAGENT_TOOL_NAME,
                json!({ "prompt": "edit 1", "profile": "editor" }),
            ),
            tool_call(
                "m2",
                INVOKE_SUBAGENT_TOOL_NAME,
                json!({ "prompt": "edit 2", "profile": "editor" }),
            ),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let mut_agent = AgentTestBuilder::new(dir.path())
        .wire(mut_parent_wire)
        .tools(mut_parent_tools)
        .session_mode(SessionMode::Yolo)
        .build();
    let mut_events: Vec<AgentEvent> = mut_agent
        .run(
            vec![Message::user("serial subagents")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert_all_tool_results_ok(&mut_events, &["m1", "m2"]);
    assert_eq!(serial_total.load(Ordering::SeqCst), 2);
    assert_eq!(serial_max_active.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn exit_plan_mode_and_ask_user_stay_strictly_serial() {
    let dir = tempdir().expect("create tempdir");

    let exit_spec = exit_plan_mode_spec();
    assert!(exit_spec.read_only);
    assert!(!exit_spec.parallel_safe);

    let ask_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let ask_tool = AskUserTool::new(Arc::new(LoggingElicitationHandler {
        log: Arc::clone(&ask_log),
    }));
    let ask_spec = ask_tool.spec();
    assert!(ask_spec.read_only);
    assert!(!ask_spec.parallel_safe);

    let mut interactive_tools = ToolRegistry::new();
    interactive_tools.register(Arc::new(ask_tool));
    interactive_tools.register(Arc::new(LoggedParallelTool {
        name: "read_fast",
        log: Arc::clone(&ask_log),
    }));

    let interactive_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            tool_call("a1", ASK_USER_TOOL_NAME, json!({ "message": "proceed?" })),
            tool_call("a2", "read_fast", json!({})),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let interactive_agent = AgentTestBuilder::new(dir.path())
        .wire(interactive_wire)
        .tools(interactive_tools)
        .build();
    let events: Vec<AgentEvent> = interactive_agent
        .run(vec![Message::user("ask then read")], RunOptions::default())
        .collect()
        .await;

    assert_all_tool_results_ok(&events, &["a1", "a2"]);
    let entries = ask_log.lock().expect("lock ask_log").clone();
    assert_eq!(
        entries,
        vec![
            "start:ask_user",
            "end:ask_user",
            "start:read_fast",
            "end:read_fast",
        ]
    );
}

fn tool_call(id: &str, name: &str, arguments: Value) -> ResponseEvent {
    ResponseEvent::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        thought_signature: None,
    }
}

fn assert_all_tool_results_ok(events: &[AgentEvent], expected_ids: &[&str]) {
    let results: Vec<(&str, bool, &str)> = events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::ToolResult {
                call_id,
                is_error,
                content,
                ..
            } => Some((call_id.as_str(), *is_error, content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        expected_ids.len(),
        "unexpected ToolResult count: {results:?}"
    );
    for expected_id in expected_ids {
        let Some((_, is_error, content)) = results.iter().find(|(id, _, _)| id == expected_id)
        else {
            panic!("missing ToolResult for `{expected_id}` in {results:?}");
        };
        assert!(
            !is_error,
            "expected ToolResult `{expected_id}` to succeed, got error: {content}"
        );
    }
}

fn committed_tool_result_ids(req: &Request) -> Vec<&str> {
    req.messages
        .last()
        .expect("tool result message")
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect()
}

fn pos(entries: &[String], target: &str) -> usize {
    entries
        .iter()
        .position(|entry| entry == target)
        .unwrap_or_else(|| panic!("missing `{target}` in {entries:?}"))
}

fn live_tool_result_ids(events: &[AgentEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect()
}

fn subagent_test_profiles() -> Arc<BTreeMap<String, AgentProfile>> {
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "explorer".to_owned(),
        AgentProfile {
            read_only: true,
            ..AgentProfile::default()
        },
    );
    profiles.insert("editor".to_owned(), AgentProfile::default());
    Arc::new(profiles)
}

fn subagent_test_tools() -> Arc<ToolRegistry> {
    let mut child_tools = ToolRegistry::new();
    child_tools.register(Arc::new(StubTool::new("read").read_only().parallel_safe()));
    child_tools.register(Arc::new(StubTool::new("write")));
    Arc::new(child_tools)
}

struct BarrierTool {
    name: &'static str,
    barrier: Arc<Barrier>,
    log: Option<Arc<Mutex<Vec<String>>>>,
}

#[async_trait]
impl Tool for BarrierTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "barrier tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let name = self.name;
        if let Some(log) = &self.log {
            log.lock().expect("lock log").push(format!("start:{name}"));
        }
        tokio::time::timeout(TEST_TIMEOUT, self.barrier.wait())
            .await
            .map_err(|_| ToolError::PreconditionFailed("barrier timed out".into()))?;
        if let Some(log) = &self.log {
            log.lock().expect("lock log").push(format!("end:{name}"));
        }
        Ok(ToolOutput::ok(format!("ok:{name}")))
    }
}

struct ConcurrencyCapTool {
    name: &'static str,
    cap: usize,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    entered: Arc<AtomicUsize>,
    release_tx: watch::Sender<bool>,
}

#[async_trait]
impl Tool for ConcurrencyCapTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "cap tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        update_max(&self.max_active, current);
        let count = self.entered.fetch_add(1, Ordering::SeqCst) + 1;
        if count == self.cap {
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            _ = self.release_tx.send(true);
        } else if count < self.cap {
            let mut rx = self.release_tx.subscribe();
            tokio::time::timeout(TEST_TIMEOUT, rx.wait_for(|released| *released))
                .await
                .map_err(|_| ToolError::PreconditionFailed("cap gate timed out".into()))?
                .map_err(|_| ToolError::PreconditionFailed("cap gate closed".into()))?;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("ok"))
    }
}

struct LoggedSerialTool {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for LoggedSerialTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "serial tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let name = self.name;
        self.log
            .lock()
            .expect("lock log")
            .push(format!("start:{name}"));
        tokio::task::yield_now().await;
        self.log
            .lock()
            .expect("lock log")
            .push(format!("end:{name}"));
        Ok(ToolOutput::ok(format!("ok:{name}")))
    }
}

struct WaitForNotifyTool {
    name: &'static str,
    deferred: bool,
    wait_for: Arc<Notify>,
}

#[async_trait]
impl Tool for WaitForNotifyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "slow tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: self.deferred,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let name = self.name;
        tokio::time::timeout(TEST_TIMEOUT, self.wait_for.notified())
            .await
            .map_err(|_| ToolError::PreconditionFailed("wait_for timed out".into()))?;
        Ok(ToolOutput::ok(format!("done:{name}")))
    }
}

struct SignalNotifyTool {
    name: &'static str,
    deferred: bool,
    notify: Arc<Notify>,
}

#[async_trait]
impl Tool for SignalNotifyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "fast tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: self.deferred,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let name = self.name;
        self.notify.notify_one();
        Ok(ToolOutput::ok(format!("done:{name}")))
    }
}

struct DynamicModeTool {
    log: Arc<Mutex<Vec<String>>>,
    tail_barrier: Arc<Barrier>,
}

#[async_trait]
impl Tool for DynamicModeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dyn_tool".into(),
            description: "dynamic parallel safety tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    fn is_parallel_safe(&self, _spec: &ToolSpec, arguments: &Value) -> bool {
        arguments.get("mode").and_then(Value::as_str) == Some("read")
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let tag = args["tag"].as_str().unwrap_or("");
        let mode = args["mode"].as_str().unwrap_or("");
        self.log
            .lock()
            .expect("lock log")
            .push(format!("start:{tag}:{mode}"));
        if matches!(tag, "c2" | "c3") {
            tokio::time::timeout(TEST_TIMEOUT, self.tail_barrier.wait())
                .await
                .map_err(|_| ToolError::PreconditionFailed("tail barrier timed out".into()))?;
        } else {
            tokio::task::yield_now().await;
        }
        self.log
            .lock()
            .expect("lock log")
            .push(format!("end:{tag}:{mode}"));
        Ok(ToolOutput::ok(format!("{tag}:{mode}")))
    }
}

struct MutatingParallelBarrierTool {
    name: &'static str,
    barrier: Arc<Barrier>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for MutatingParallelBarrierTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "mutating parallel tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::timeout(TEST_TIMEOUT, self.barrier.wait())
            .await
            .map_err(|_| ToolError::PreconditionFailed("barrier timed out".into()))?;
        Ok(ToolOutput::ok("ok"))
    }
}

struct SerializedCachingPermissionHandler {
    cache: Arc<SessionPermissionCache>,
    prompt_count: Arc<AtomicUsize>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

#[async_trait]
impl PermissionHandler for SerializedCachingPermissionHandler {
    fn lookup_cached(&self, request: &PermissionRequest<'_>) -> Option<PermissionDecision> {
        self.cache.lookup(request)
    }

    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
        let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        update_max(&self.max_in_flight, current);
        self.prompt_count.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        _ = self.cache.record(request, PermissionDecision::Allow);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        PermissionDecision::Allow
    }
}

struct CountingAllowHandler(Arc<AtomicUsize>);

#[async_trait]
impl PermissionHandler for CountingAllowHandler {
    async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
        self.0.fetch_add(1, Ordering::SeqCst);
        PermissionDecision::Allow
    }
}

struct SwitchToPlanOnSecondPrompt {
    mode: Arc<RwLock<SessionMode>>,
    seen: AtomicUsize,
}

#[async_trait]
impl PermissionHandler for SwitchToPlanOnSecondPrompt {
    async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
        let count = self.seen.fetch_add(1, Ordering::SeqCst);
        if count == 1 {
            *self.mode.write().expect("lock session mode") = SessionMode::Plan;
        }
        PermissionDecision::Allow
    }
}

struct DenyNamedToolHandler(&'static str);

#[async_trait]
impl PermissionHandler for DenyNamedToolHandler {
    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
        if request.tool_name == self.0 {
            PermissionDecision::Deny
        } else {
            PermissionDecision::Allow
        }
    }
}

struct PendOnSecondPrompt {
    seen: AtomicUsize,
    entered_second: Arc<Notify>,
}

#[async_trait]
impl PermissionHandler for PendOnSecondPrompt {
    async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
        let count = self.seen.fetch_add(1, Ordering::SeqCst);
        if count == 1 {
            self.entered_second.notify_one();
            std::future::pending::<PermissionDecision>().await
        } else {
            PermissionDecision::Allow
        }
    }
}

struct PendingParallelTool {
    name: &'static str,
    entered: Arc<Notify>,
    dropped: Arc<Notify>,
}

#[async_trait]
impl Tool for PendingParallelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "pending parallel tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let _guard = DropNotifier(Arc::clone(&self.dropped));
        self.entered.notify_one();
        std::future::pending::<Result<ToolOutput, ToolError>>().await
    }
}

struct DropNotifier(Arc<Notify>);

impl Drop for DropNotifier {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct DropSignalTool {
    name: &'static str,
    on_drop: Arc<Notify>,
}

impl Drop for DropSignalTool {
    fn drop(&mut self) {
        self.on_drop.notify_one();
    }
}

#[async_trait]
impl Tool for DropSignalTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "drop signal tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("second ok"))
    }
}

struct BarrierWire {
    barrier: Arc<Barrier>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

#[async_trait]
impl Wire for BarrierWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        update_max(&self.max_active, current);
        tokio::time::timeout(TEST_TIMEOUT, self.barrier.wait())
            .await
            .expect("child wire barrier timed out");
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ResponseEvent::TextDelta("child ok".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])))
    }
}

struct OverlapCheckingWire {
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    total_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Wire for OverlapCheckingWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        self.total_calls.fetch_add(1, Ordering::SeqCst);
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        update_max(&self.max_active, current);
        tokio::task::yield_now().await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ResponseEvent::TextDelta("serial child ok".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])))
    }
}

struct LoggedParallelTool {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for LoggedParallelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "parallel tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let name = self.name;
        self.log
            .lock()
            .expect("lock log")
            .push(format!("start:{name}"));
        tokio::task::yield_now().await;
        self.log
            .lock()
            .expect("lock log")
            .push(format!("end:{name}"));
        Ok(ToolOutput::ok(format!("ok:{name}")))
    }
}

struct LoggingElicitationHandler {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ElicitationHandler for LoggingElicitationHandler {
    fn supports_form(&self) -> bool {
        true
    }

    async fn elicit(
        &self,
        _request: ElicitationRequest,
        _cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        self.log
            .lock()
            .expect("lock log")
            .push("start:ask_user".into());
        tokio::task::yield_now().await;
        self.log
            .lock()
            .expect("lock log")
            .push("end:ask_user".into());
        let mut content = BTreeMap::new();
        content.insert("response".to_owned(), json!("yes"));
        Ok(ElicitationOutcome::Accept {
            content: Some(content),
        })
    }
}

fn update_max(max_active: &AtomicUsize, current: usize) {
    let mut observed = max_active.load(Ordering::SeqCst);
    while current > observed {
        match max_active.compare_exchange(observed, current, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(actual) => observed = actual,
        }
    }
}
