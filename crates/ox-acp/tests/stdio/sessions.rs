//! Concurrent sessions, FIFO prompt queuing, targeted cancellation, and mid-turn steering tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_acp::{AcpSession, SessionHostConfig};
use ox_core::agent::{Agent, AgentConfig};
use ox_core::client::{ResponseEvent, StopReason, Usage, Wire};
use ox_core::config::CompactionConfig;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginManager, PluginManifest};
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, events_turn,
    text_turn, tool_call_turn,
};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_jsonrpc::{INVALID_PARAMS, INVALID_REQUEST};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{
    BlockingTool, BlockingWire, GatedTool, NotifyingBlockingWire, StubReadTool, StubWriteTool,
    TestHarness, TwoPhaseWire, collect_message_text, make_agent,
};

#[tokio::test]
async fn concurrent_sessions_run_in_parallel_with_independent_permissions_and_non_blocking_close()
-> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let per_session_wires: Arc<Mutex<Vec<Arc<dyn Wire>>>> = Arc::new(Mutex::new(vec![
        Arc::new(ScriptedWire::from_turns([
            tool_call_turn("c-a", "write_stub", json!({})),
            text_turn("done A"),
        ])),
        Arc::new(ScriptedWire::from_turns([
            tool_call_turn("c-b", "write_stub", json!({})),
            text_turn("done B"),
        ])),
        Arc::new(BlockingWire),
    ]));
    let wires_for_factory = Arc::clone(&per_session_wires);

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let wire = wires_for_factory.lock().expect("lock wires").remove(0);
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubWriteTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(wire)
            .tools(tools)
            .session_mode(SessionMode::Manual)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_a = harness.new_session(1).await?;
    let session_b = harness.new_session(2).await?;
    let session_c = harness.new_session(3).await?;

    harness.send_prompt(10, &session_a, json!("run A")).await?;
    harness.send_prompt(11, &session_b, json!("run B")).await?;

    let mut perm_a: Option<String> = None;
    let mut perm_b: Option<String> = None;
    while perm_a.is_none() || perm_b.is_none() {
        let frame = harness.read().await?;
        if frame.get("method") == Some(&json!("session/request_permission")) {
            let req_id = frame["id"].as_str().expect("perm id").to_owned();
            let sid = frame["params"]["sessionId"]
                .as_str()
                .expect("sessionId")
                .to_owned();
            if sid == session_a {
                perm_a = Some(req_id);
            } else if sid == session_b {
                perm_b = Some(req_id);
            }
        }
    }
    let perm_a = perm_a.expect("perm_a");
    let perm_b = perm_b.expect("perm_b");
    assert_ne!(perm_a, perm_b);

    harness
        .send_rpc(12, "session/close", Some(json!({ "sessionId": session_c })))
        .await?;

    harness
        .send_permission_outcome(&perm_b, "allow_once")
        .await?;
    harness
        .send_permission_outcome(&perm_a, "allow_once")
        .await?;

    let mut responses: BTreeMap<i64, Value> = BTreeMap::new();
    while responses.len() < 3 {
        let frame = harness.read().await?;
        if let Some(id) = frame.get("id").and_then(Value::as_i64)
            && matches!(id, 10..=12)
        {
            responses.insert(id, frame);
        }
    }
    assert_eq!(responses[&10]["result"]["stopReason"], "end_turn");
    assert_eq!(responses[&11]["result"]["stopReason"], "end_turn");
    assert_eq!(
        responses[&12]["result"],
        json!({ "closed": true, "detached": false, "remainingClients": 0 })
    );

    harness.send_rpc(13, "shutdown", None).await?;
    let shutdown = harness.read().await?;
    assert_eq!(shutdown["id"], 13);
    harness.finish().await
}

#[tokio::test]
async fn per_session_prompt_queue_runs_fifo_after_mid_turn_compaction() -> Result<()> {
    let dir = TempDir::new()?;
    std::fs::write(dir.path().join("note.txt"), "data\n")?;
    let default_cwd = dir.path().to_path_buf();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "name": "compactor",
        "version": "0.1.0",
        "protocol_version": 1,
        "compaction": true,
    }))?;
    let compactor = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("compaction/compact", |_| {
                ScriptedReply::Result(json!({ "summary": "compacted summary of turn 1" }))
            })
            .connect()
            .await
            .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![compactor]));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("history reply"),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 900,
                output_tokens: 100,
                ..Usage::default()
            }),
            ResponseEvent::ToolCall {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "note.txt" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 950,
                output_tokens: 50,
                ..Usage::default()
            }),
            ResponseEvent::TextDelta("compacted turn done".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]),
        text_turn("queued prompt reply"),
    ]));
    let wire_for_factory = Arc::clone(&wire) as Arc<dyn Wire>;

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut config = AgentConfig::new(TEST_MODEL);
        config.context_window = Some(1_000);
        config.compaction = CompactionConfig {
            enabled: true,
            auto_compact_pct: 80,
            reserve_tokens: 100,
            keep_recent_tokens: 0,
            ..CompactionConfig::default()
        };
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubReadTool));
        let agent = Agent::new(
            Arc::clone(&wire_for_factory),
            Arc::new(tools),
            ToolContext::new(req.cwd.unwrap_or_else(|| default_cwd.clone())),
            config,
        )
        .with_plugins(Arc::clone(&plugins));
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &session_id, json!("setup history"))
        .await?;
    while harness.read().await?.get("id") != Some(&json!(2)) {}

    harness
        .send_prompt(3, &session_id, json!("trigger compact"))
        .await?;
    harness
        .send_prompt(4, &session_id, json!("queued follow-up"))
        .await?;

    let mut completion_order = Vec::new();
    while completion_order.len() < 2 {
        let frame = harness.read().await?;
        if let Some(id) = frame.get("id").and_then(Value::as_i64)
            && matches!(id, 3..=4)
        {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            completion_order.push(id);
        }
    }
    assert_eq!(completion_order, vec![3, 4]);

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 4);
    let queued_req_text = collect_message_text(&recorded[3].messages);
    assert!(queued_req_text.contains("compacted summary of turn 1"));
    assert!(queued_req_text.contains("queued follow-up"));

    harness.send_rpc(5, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 5);
    harness.finish().await
}

#[tokio::test]
async fn session_cancel_clears_queue_while_cancel_request_targets_single_prompt() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let (_gate_tx, gate_rx) = tokio::sync::mpsc::channel(4);
    let wire = Arc::new(TwoPhaseWire {
        first_reply: Mutex::new(None),
        second_rx: Mutex::new(Some(gate_rx)),
        third_reply: Mutex::new(Some("third completed".to_owned())),
    });
    let mut harness = TestHarness::spawn_with_wire(wire, default_cwd);

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(10, &session_id, json!("active prompt"))
        .await?;
    harness
        .send_prompt(11, &session_id, json!("queued to cancel"))
        .await?;
    harness
        .send_prompt(12, &session_id, json!("queued to keep"))
        .await?;

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 11 },
        }))
        .await?;
    let cancelled_queued = harness.read().await?;
    assert_eq!(cancelled_queued["id"], 11);
    assert_eq!(cancelled_queued["result"]["stopReason"], "cancelled");

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 10 },
        }))
        .await?;

    let mut results: BTreeMap<i64, Value> = BTreeMap::new();
    while results.len() < 2 {
        let frame = harness.read().await?;
        if let Some(id) = frame.get("id").and_then(Value::as_i64)
            && matches!(id, 10 | 12)
        {
            results.insert(id, frame);
        }
    }
    assert_eq!(results[&10]["result"]["stopReason"], "cancelled");
    assert_eq!(results[&12]["result"]["stopReason"], "end_turn");

    harness.send_rpc(20, "shutdown", None).await?;
    let shutdown = harness.read().await?;
    assert_eq!(shutdown["id"], 20);
    harness.finish().await?;

    let dir2 = TempDir::new()?;
    let mut harness2 =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir2.path().to_path_buf());
    let s2 = harness2.new_session(1).await?;
    harness2.send_prompt(21, &s2, json!("active")).await?;
    harness2.send_prompt(22, &s2, json!("queued 1")).await?;
    harness2.send_prompt(23, &s2, json!("queued 2")).await?;

    harness2.send_cancel(24, &s2).await?;

    let mut cancel_all: BTreeMap<i64, Value> = BTreeMap::new();
    while cancel_all.len() < 4 {
        let frame = harness2.read().await?;
        if let Some(id) = frame.get("id").and_then(Value::as_i64)
            && matches!(id, 21..=24)
        {
            cancel_all.insert(id, frame);
        }
    }
    assert_eq!(cancel_all[&24]["result"], json!({}));
    assert_eq!(cancel_all[&21]["result"]["stopReason"], "cancelled");
    assert_eq!(cancel_all[&22]["result"]["stopReason"], "cancelled");
    assert_eq!(cancel_all[&23]["result"]["stopReason"], "cancelled");

    harness2.send_rpc(25, "shutdown", None).await?;
    let shutdown2 = harness2.read().await?;
    assert_eq!(shutdown2["id"], 25);
    harness2.finish().await
}

#[tokio::test]
async fn session_load_drains_active_worker_before_replaying_history() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire_entered = Arc::new(tokio::sync::Notify::new());
    let wire_entered_clone = Arc::clone(&wire_entered);
    let session_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let session_count_clone = Arc::clone(&session_count);

    let mut config = SessionHostConfig::stdio(1024);
    config.session_store = Some(Arc::clone(&store));
    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let idx = session_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let wire: Arc<dyn Wire> = if idx == 0 {
            Arc::new(NotifyingBlockingWire(Arc::clone(&wire_entered_clone)))
        } else {
            Arc::new(ScriptedWire::from_turns([text_turn("reloaded reply")]))
        };
        Ok(AcpSession::new(make_agent(
            wire,
            req.cwd.unwrap_or_else(|| default_cwd.clone()),
        )))
    });

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &session_id, json!("in-flight prompt before reload"))
        .await?;
    wire_entered.notified().await;

    harness
        .send_rpc(3, "session/load", Some(json!({ "sessionId": session_id })))
        .await?;

    let mut prompt_cancelled_idx = None;
    let mut first_replay_idx = None;
    let mut replayed_user_texts = Vec::new();
    let mut frame_idx = 0usize;
    loop {
        let frame = harness.read().await?;
        if frame.get("id") == Some(&json!(2)) {
            assert_eq!(frame["result"]["stopReason"], "cancelled");
            prompt_cancelled_idx = Some(frame_idx);
        } else if let Some(update) = frame.pointer("/params/update")
            && update["sessionUpdate"] == "user_message_chunk"
        {
            first_replay_idx.get_or_insert(frame_idx);
            if let Some(text) = update["content"]["text"].as_str() {
                replayed_user_texts.push(text.to_owned());
            }
        } else if frame.get("id") == Some(&json!(3)) {
            assert!(frame.get("result").is_some());
            break;
        }
        frame_idx += 1;
    }

    let cancel_idx = prompt_cancelled_idx.expect("active prompt must cancel before load finishes");
    let replay_idx = first_replay_idx.expect("session/load must replay persisted prompt");
    assert!(
        cancel_idx < replay_idx,
        "old worker must drain before session/load replays history"
    );
    assert_eq!(replayed_user_texts, vec!["in-flight prompt before reload"]);

    harness
        .send_prompt(4, &session_id, json!("follow-up after reload"))
        .await?;
    loop {
        let frame = harness.read().await?;
        if frame.get("id") == Some(&json!(4)) {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }

    let persisted = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&session_id)?;
    assert_eq!(persisted.len(), 3);

    harness.send_rpc(5, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 5);
    harness.finish().await
}

#[tokio::test]
async fn session_steering_supports_queue_and_interrupt_modes() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();

    let (tool_started_tx, tool_started_rx) = tokio::sync::oneshot::channel();
    let (tool_release_tx, tool_release_rx) = tokio::sync::oneshot::channel();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call-steer-1", "gate_tool", json!({})),
        text_turn("steered queue reply"),
        tool_call_turn("call-steer-2", "block_forever", json!({})),
        text_turn("steered interrupt reply"),
    ]));
    let wire_for_factory = Arc::clone(&wire) as Arc<dyn Wire>;
    let tool_started = Arc::new(Mutex::new(Some(tool_started_tx)));
    let tool_release = Arc::new(Mutex::new(Some(tool_release_rx)));
    let (block_started_tx, block_started_rx) = tokio::sync::oneshot::channel();
    let (block_dropped_tx, block_dropped_rx) = tokio::sync::oneshot::channel();
    let block_started = Arc::new(Mutex::new(Some(block_started_tx)));
    let block_dropped = Arc::new(Mutex::new(Some(block_dropped_tx)));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(GatedTool {
            started: Arc::clone(&tool_started),
            release: Arc::clone(&tool_release),
        }));
        tools.register(Arc::new(BlockingTool {
            started: Mutex::new(block_started.lock().expect("lock").take()),
            dropped: Mutex::new(block_dropped.lock().expect("lock").take()),
        }));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(Arc::clone(&wire_for_factory))
            .tools(tools)
            .session_mode(SessionMode::Yolo)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(10, &session_id, json!("start queue steer"))
        .await?;
    tool_started_rx.await.expect("gate tool started");
    harness
        .send_rpc(
            11,
            "_session/steering",
            Some(json!({
                "sessionId": session_id,
                "prompt": "follow up after tool",
                "mode": "queue",
            })),
        )
        .await?;
    while harness.read().await?.get("id") != Some(&json!(11)) {}
    _ = tool_release_tx.send(());
    expect_steered_turn(&mut harness, 10, None, "queue", "follow up after tool").await?;

    harness
        .send_prompt(20, &session_id, json!("start interrupt steer"))
        .await?;
    block_started_rx.await.expect("blocking tool started");
    harness
        .send_rpc(
            21,
            "_session/steering",
            Some(json!({
                "sessionId": session_id,
                "prompt": "stop tool and pivot",
                "mode": "interrupt",
            })),
        )
        .await?;
    block_dropped_rx
        .await
        .expect("interrupt steering must cancel active tool");
    expect_steered_turn(
        &mut harness,
        20,
        Some(21),
        "interrupt",
        "stop tool and pivot",
    )
    .await?;

    harness.send_rpc(30, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 30);
    harness.finish().await
}

async fn expect_steered_turn(
    harness: &mut TestHarness,
    prompt_id: i64,
    steer_id: Option<i64>,
    expected_mode: &str,
    expected_text: &str,
) -> Result<()> {
    let mut saw_steer_ack = steer_id.is_none();
    let mut saw_update = false;
    loop {
        let frame = harness.read().await?;
        if let Some(sid) = steer_id
            && frame.get("id") == Some(&json!(sid))
        {
            assert_eq!(frame["result"], json!({}));
            saw_steer_ack = true;
        } else if let Some(update) = frame.pointer("/params/update")
            && update["sessionUpdate"] == "steering_injected"
        {
            assert_eq!(update["mode"], expected_mode);
            assert_eq!(
                update["content"],
                json!([{ "type": "text", "text": expected_text }])
            );
            saw_update = true;
        } else if frame.get("id") == Some(&json!(prompt_id)) {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_steer_ack);
    assert!(saw_update);
    Ok(())
}

#[tokio::test]
async fn session_steering_advertises_capability_and_validates_errors() -> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"]["steering"],
        true
    );

    let session_id = harness.new_session(2).await?;

    harness
        .send_rpc(
            3,
            "_session/steering",
            Some(json!({ "sessionId": session_id, "prompt": "too early" })),
        )
        .await?;
    let idle_err = harness.read().await?;
    assert_eq!(idle_err["id"], 3);
    assert_eq!(idle_err["error"]["code"], INVALID_REQUEST);
    let idle_msg = idle_err["error"]["message"]
        .as_str()
        .expect("idle steering error message");
    assert!(
        idle_msg.contains(&session_id),
        "expected session id `{session_id}` in `{idle_msg}`"
    );

    harness
        .send_rpc(
            4,
            "_session/steering",
            Some(json!({ "sessionId": "missing", "prompt": "nope" })),
        )
        .await?;
    let unknown_err = harness.read().await?;
    assert_eq!(unknown_err["id"], 4);
    assert_eq!(unknown_err["error"]["code"], INVALID_REQUEST);

    harness
        .send_rpc(
            5,
            "_session/steering",
            Some(json!({
                "sessionId": session_id,
                "prompt": "bad mode",
                "mode": "sideways"
            })),
        )
        .await?;
    let bad_mode = harness.read().await?;
    assert_eq!(bad_mode["id"], 5);
    assert_eq!(bad_mode["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            6,
            "_session/steering",
            Some(json!({ "sessionId": session_id, "prompt": "   " })),
        )
        .await?;
    let empty_err = harness.read().await?;
    assert_eq!(empty_err["id"], 6);
    assert_eq!(empty_err["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(7, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 7);
    harness.finish().await
}
