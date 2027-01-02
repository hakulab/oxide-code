//! Integration tests for additive private `_session/*` RPCs and `session/fork` `readOnly`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream;
use ox_acp::{AcpSession, SessionHostConfig};
use ox_core::agent::AgentConfig;
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use ox_core::config::{AttachmentsConfig, CompactionConfig};
use ox_core::message::ToolSpec;
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, StubTool, TEST_MODEL, text_turn, tool_call_turn,
};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ox_jsonrpc::{INVALID_PARAMS, INVALID_REQUEST};
use ox_protocol::plugin::FileChangeSnapshot;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

use super::support::{TestHarness, connect_compact_and_prompt_plugins, send_prompt_and_read_reply};

#[tokio::test]
async fn session_rewind_restores_file_snapshots_persists_sqlite_and_rejects_errors() -> Result<()> {
    let dir = TempDir::new()?;
    let target_file = dir.path().join("notes.txt");
    std::fs::write(&target_file, b"v1")?;

    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("reply 1"),
        text_turn("reply 2"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));

    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build();
        Ok(AcpSession::new(agent))
    });

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(init["result"]["agentCapabilities"]["_meta"]["rewind"], true);

    let session_id = harness.new_session(2).await?;
    _ = send_prompt_and_read_reply(&mut harness, 3, &session_id, "first turn", &[]).await?;
    _ = send_prompt_and_read_reply(&mut harness, 4, &session_id, "second turn", &[]).await?;

    seed_file_snapshot(&store, &session_id, &target_file)?;

    harness
        .send_rpc(
            5,
            "_session/rewind",
            Some(json!({ "sessionId": session_id, "turnIndex": 1 })),
        )
        .await?;
    let (update, rewind_resp) = read_rewind_response(&mut harness, 5).await?;
    assert_eq!(update["turnIndex"], 1);
    assert_eq!(update["messageCount"], 2);
    assert_eq!(update["filesOnly"], false);
    assert_eq!(update["restoredFiles"][0]["outcome"], "restored");
    assert_eq!(rewind_resp["result"]["turnIndex"], 1);
    assert_eq!(rewind_resp["result"]["messageCount"], 2);
    assert_eq!(
        rewind_resp["result"]["messages"]
            .as_array()
            .expect("messages array")
            .len(),
        2
    );
    assert_eq!(
        rewind_resp["result"]["restoredFiles"][0]["outcome"],
        "restored"
    );
    assert_eq!(std::fs::read(&target_file)?, b"v1");
    assert_eq!(
        lock_unpoisoned(&store)
            .load_hydrated_active_messages(&session_id)?
            .len(),
        2
    );

    harness
        .send_rpc(
            6,
            "_session/rewind",
            Some(json!({ "sessionId": session_id, "turnIndex": 99 })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            7,
            "_session/rewind",
            Some(json!({ "sessionId": "missing-session", "turnIndex": 0 })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            8,
            "_session/rewind",
            Some(json!({
                "sessionId": session_id,
                "turnIndex": 0,
                "filesOnly": true,
                "restoreFiles": false,
            })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(9, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 9);
    harness.finish().await
}

#[tokio::test]
async fn session_rewind_modes_and_conflict_policy() -> Result<()> {
    let dir = TempDir::new()?;
    let target_file = dir.path().join("conflict.txt");
    std::fs::write(&target_file, b"v1")?;

    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("reply 1"),
        text_turn("reply 2"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));

    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    _ = send_prompt_and_read_reply(&mut harness, 2, &session_id, "first", &[]).await?;
    _ = send_prompt_and_read_reply(&mut harness, 3, &session_id, "second", &[]).await?;

    seed_file_snapshot(&store, &session_id, &target_file)?;
    std::fs::write(&target_file, b"external-drift")?;

    harness
        .send_rpc(
            4,
            "_session/rewind",
            Some(json!({
                "sessionId": session_id,
                "turnIndex": 1,
                "filesOnly": true,
            })),
        )
        .await?;
    let (skip_update, skip_resp) = read_rewind_response(&mut harness, 4).await?;
    assert_eq!(skip_update["filesOnly"], true);
    assert_eq!(skip_update["messageCount"], 4);
    assert_eq!(
        skip_resp["result"]["restoredFiles"][0]["outcome"],
        "skipped_conflict"
    );
    assert_eq!(std::fs::read(&target_file)?, b"external-drift");

    harness
        .send_rpc(
            5,
            "_session/rewind",
            Some(json!({
                "sessionId": session_id,
                "turnIndex": 1,
                "filesOnly": true,
                "forceOverwrite": true,
            })),
        )
        .await?;
    let (force_update, force_resp) = read_rewind_response(&mut harness, 5).await?;
    assert_eq!(force_update["filesOnly"], true);
    assert_eq!(
        force_resp["result"]["restoredFiles"][0]["outcome"],
        "restored"
    );
    assert_eq!(std::fs::read(&target_file)?, b"v1");

    std::fs::write(&target_file, b"keep-on-chat-only")?;
    harness
        .send_rpc(
            6,
            "_session/rewind",
            Some(json!({
                "sessionId": session_id,
                "turnIndex": 1,
                "restoreFiles": false,
            })),
        )
        .await?;
    let (chat_update, chat_resp) = read_rewind_response(&mut harness, 6).await?;
    assert_eq!(chat_update["filesOnly"], false);
    assert_eq!(chat_resp["result"]["messageCount"], 2);
    assert_eq!(chat_resp["result"]["restoredFiles"], json!([]));
    assert_eq!(std::fs::read(&target_file)?, b"keep-on-chat-only");

    harness.send_rpc(7, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 7);
    harness.finish().await
}

#[tokio::test]
async fn session_rewind_ephemeral_sessions() -> Result<()> {
    let dir = TempDir::new()?;
    let eph_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("eph 1"),
        text_turn("eph 2"),
    ]));
    let eph_cwd = dir.path().to_path_buf();
    let mut eph = TestHarness::spawn_with_factory(move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| eph_cwd.clone()))
            .wire(Arc::clone(&eph_wire))
            .build();
        Ok(AcpSession::new(agent))
    });
    let eph_id = eph.new_session(1).await?;
    _ = send_prompt_and_read_reply(&mut eph, 2, &eph_id, "one", &[]).await?;
    _ = send_prompt_and_read_reply(&mut eph, 3, &eph_id, "two", &[]).await?;

    eph.send_rpc(
        4,
        "_session/rewind",
        Some(json!({ "sessionId": eph_id, "turnIndex": 0, "filesOnly": true })),
    )
    .await?;
    assert_eq!(eph.read().await?["error"]["code"], INVALID_PARAMS);

    eph.send_rpc(
        5,
        "_session/rewind",
        Some(json!({ "sessionId": eph_id, "turnIndex": 5 })),
    )
    .await?;
    assert_eq!(eph.read().await?["error"]["code"], INVALID_PARAMS);

    eph.send_rpc(
        6,
        "_session/rewind",
        Some(json!({ "sessionId": eph_id, "turnIndex": 1 })),
    )
    .await?;
    let (_, eph_resp) = read_rewind_response(&mut eph, 6).await?;
    assert_eq!(eph_resp["result"]["messageCount"], 2);

    eph.send_rpc(7, "shutdown", None).await?;
    assert_eq!(eph.read().await?["id"], 7);
    eph.finish().await
}

#[tokio::test]
async fn session_compact_streams_compaction_updates_and_handles_nothing_to_compact() -> Result<()> {
    let dir = TempDir::new()?;
    let plugins = connect_compact_and_prompt_plugins().await;
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("turn 1 reply"),
        text_turn("turn 2 reply"),
    ]));
    let cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.context_window = Some(100_000);
        cfg.compaction = CompactionConfig {
            enabled: true,
            keep_recent_tokens: 1,
            ..CompactionConfig::default()
        };
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .config(cfg)
            .build()
            .with_plugins(Arc::clone(&plugins));
        Ok(AcpSession::new(agent))
    });

    harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({
                "protocolVersion": 1,
                "clientCapabilities": { "session": { "compaction": true } }
            })),
        )
        .await?;
    let init = harness.read().await?;
    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"]["compact"],
        true
    );

    let session_id = harness.new_session(2).await?;

    harness
        .send_rpc(
            3,
            "_session/compact",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    let (empty_statuses, empty_resp) = read_compact_statuses(&mut harness, 3).await?;
    assert_eq!(empty_statuses, vec!["in_progress"]);
    assert_eq!(empty_resp["result"]["compacted"], false);
    assert_eq!(empty_resp["result"]["reason"], "nothing_to_compact");

    _ = send_prompt_and_read_reply(&mut harness, 4, &session_id, "first turn", &[]).await?;
    _ = send_prompt_and_read_reply(&mut harness, 5, &session_id, "second turn", &[]).await?;

    harness
        .send_rpc(
            6,
            "_session/compact",
            Some(json!({ "sessionId": session_id, "focus": "keep key facts" })),
        )
        .await?;
    let (statuses, compact_resp) = read_compact_statuses(&mut harness, 6).await?;
    assert_eq!(statuses, vec!["in_progress", "completed"]);
    assert_eq!(compact_resp["result"]["compacted"], true);
    assert!(
        compact_resp["result"]["summaryChars"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );

    harness
        .send_rpc(7, "_session/compact", Some(json!({ "sessionId": "nope" })))
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
}

#[tokio::test]
async fn session_btw_streams_tagged_updates_without_persisting_to_sqlite() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("main reply"),
        text_turn("btw answer"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));

    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build();
        Ok(AcpSession::new(agent))
    });

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(init["result"]["agentCapabilities"]["_meta"]["btw"], true);

    let session_id = harness.new_session(2).await?;
    _ = send_prompt_and_read_reply(&mut harness, 3, &session_id, "hello main", &[]).await?;

    let before_count = lock_unpoisoned(&store)
        .load_hydrated_active_messages(&session_id)?
        .len();
    assert_eq!(before_count, 2);

    harness
        .send_rpc(
            4,
            "_session/btw",
            Some(json!({
                "sessionId": session_id,
                "prompt": "quick side question",
                "btwId": "btw-42",
            })),
        )
        .await?;

    let mut btw_text = String::new();
    let btw_resp = loop {
        let frame = harness.read().await?;
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            assert_eq!(frame["params"]["_meta"]["btwId"], "btw-42");
            if frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && let Some(chunk) = frame["params"]["update"]["content"]["text"].as_str()
            {
                btw_text.push_str(chunk);
            }
            continue;
        }
        if frame["id"] == 4 {
            break frame;
        }
    };
    assert_eq!(btw_text, "btw answer");
    assert_eq!(btw_resp["result"]["ok"], true);
    assert_eq!(btw_resp["result"]["btwId"], "btw-42");
    assert_eq!(btw_resp["result"]["stopReason"], "end_turn");
    assert_eq!(
        lock_unpoisoned(&store)
            .load_hydrated_active_messages(&session_id)?
            .len(),
        before_count
    );

    for (id, params) in [
        (
            5,
            json!({ "sessionId": session_id, "prompt": "   ", "btwId": "btw-1" }),
        ),
        (
            6,
            json!({ "sessionId": session_id, "prompt": "hi", "btwId": "" }),
        ),
        (
            7,
            json!({ "sessionId": "missing", "prompt": "hi", "btwId": "btw-1" }),
        ),
    ] {
        harness.send_rpc(id, "_session/btw", Some(params)).await?;
        assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);
    }

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
}

#[tokio::test]
async fn concurrent_btw_during_active_turn_cancels_independently_of_main_turn() -> Result<()> {
    let dir = TempDir::new()?;
    let tool_started = Arc::new(Notify::new());
    let tool_release = Arc::new(Notify::new());
    let btw_started = Arc::new(Notify::new());
    let tool: Arc<dyn Tool> = Arc::new(GatedTool {
        started: Arc::clone(&tool_started),
        release: Arc::clone(&tool_release),
    });
    let wire: Arc<dyn Wire> = Arc::new(HangingSecondTurnWire {
        calls: AtomicUsize::new(0),
        btw_started: Arc::clone(&btw_started),
    });
    let cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::clone(&tool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .tools(tools)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &session_id, json!("start main"))
        .await?;
    tool_started.notified().await;

    harness
        .send_rpc(
            3,
            "_session/btw",
            Some(json!({
                "sessionId": session_id,
                "prompt": "concurrent side question",
                "btwId": "btw-cancel-1",
            })),
        )
        .await?;
    btw_started.notified().await;

    harness
        .send_rpc(4, "$/cancel_request", Some(json!({ "requestId": 3 })))
        .await?;

    let mut saw_cancel_ack = false;
    let mut saw_btw_cancelled = false;
    while !(saw_cancel_ack && saw_btw_cancelled) {
        let frame = harness.read().await?;
        if frame["id"] == 4 {
            saw_cancel_ack = true;
        } else if frame["id"] == 3 {
            assert_eq!(frame["result"]["ok"], false);
            assert_eq!(frame["result"]["btwId"], "btw-cancel-1");
            assert_eq!(frame["result"]["stopReason"], "cancelled");
            saw_btw_cancelled = true;
        }
    }

    tool_release.notify_one();
    loop {
        let frame = harness.read().await?;
        if frame["id"] == 2 {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }

    harness.send_rpc(5, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 5);
    harness.finish().await
}

#[tokio::test]
async fn session_detach_task_signals_active_turn_and_handles_idle_and_missing() -> Result<()> {
    let dir = TempDir::new()?;
    let started = Arc::new(Notify::new());
    let detached = Arc::new(Notify::new());
    let tool: Arc<dyn Tool> = Arc::new(DetachableTestTool {
        started: Arc::clone(&started),
        detached: Arc::clone(&detached),
    });
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_bg", "slow_bg", json!({})),
        text_turn("done after detach"),
    ]));
    let cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::clone(&tool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .tools(tools)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_rpc(
            2,
            "_session/detach_task",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    let idle_resp = harness.read().await?;
    assert_eq!(idle_resp["id"], 2);
    assert_eq!(idle_resp["result"]["detached"], false);

    harness
        .send_rpc(
            3,
            "_session/detach_task",
            Some(json!({ "sessionId": "missing" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_prompt(4, &session_id, json!("run slow_bg"))
        .await?;
    started.notified().await;

    harness
        .send_rpc(
            5,
            "_session/rewind",
            Some(json!({ "sessionId": session_id, "turnIndex": 0 })),
        )
        .await?;
    harness
        .send_rpc(
            6,
            "_session/detach_task",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    detached.notified().await;

    let mut saw_busy_rewind = false;
    let mut saw_detach_true = false;
    loop {
        let frame = harness.read().await?;
        if frame["id"] == 5 {
            assert_eq!(frame["error"]["code"], INVALID_REQUEST);
            saw_busy_rewind = true;
        } else if frame["id"] == 6 {
            assert_eq!(frame["result"]["detached"], true);
            saw_detach_true = true;
        } else if frame["id"] == 4 {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_busy_rewind);
    assert!(saw_detach_true);

    harness.send_rpc(7, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 7);
    harness.finish().await
}

#[tokio::test]
async fn session_context_metadata_and_read_only_fork_enforce_contracts() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("source reply"),
        text_turn("forked reply"),
    ]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
    let cwd = dir.path().to_path_buf();
    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));

    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.system = Some("You are a test assistant.".to_owned());
        cfg.context_window = Some(200_000);
        cfg.compaction = CompactionConfig {
            enabled: true,
            auto_compact_pct: 80,
            ..CompactionConfig::default()
        };
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubTool::new("read").read_only()));
        tools.register(Arc::new(StubTool::new("write")));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire_dyn))
            .config(cfg)
            .tools(tools)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_rpc(
            2,
            "_session/context_metadata",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    let meta_resp = harness.read().await?;
    assert_eq!(meta_resp["id"], 2);
    assert_eq!(meta_resp["result"]["toolCount"], 2);
    assert!(
        meta_resp["result"]["promptBreakdown"]["totalTokens"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );
    assert_eq!(meta_resp["result"]["autoCompactThresholdPct"], 80);
    assert!(
        meta_resp["result"]["compactionThresholdTokens"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );

    harness
        .send_rpc(
            3,
            "_session/context_metadata",
            Some(json!({ "sessionId": "missing" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    _ = send_prompt_and_read_reply(&mut harness, 4, &session_id, "hello", &[]).await?;

    harness
        .send_rpc(
            5,
            "session/fork",
            Some(json!({ "sessionId": session_id, "readOnly": true })),
        )
        .await?;
    let fork_resp = harness.read().await?;
    assert_eq!(fork_resp["id"], 5);
    let forked_id = fork_resp["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();
    _ = harness.expect_available_commands_update(&forked_id).await?;

    harness
        .send_rpc(
            6,
            "_session/context_metadata",
            Some(json!({ "sessionId": forked_id })),
        )
        .await?;
    let forked_meta = harness.read().await?;
    assert_eq!(forked_meta["id"], 6);
    assert_eq!(forked_meta["result"]["toolCount"], 1);

    _ = send_prompt_and_read_reply(&mut harness, 7, &forked_id, "inspect", &[]).await?;
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    let forked_tool_names: Vec<&str> = recorded[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(forked_tool_names, vec!["read"]);

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
}

fn seed_file_snapshot(
    store: &Mutex<SessionStore>,
    session_id: &str,
    target_file: &Path,
) -> Result<()> {
    let staged_file = tempfile::Builder::new().prefix("ox-snap-").tempfile()?;
    std::fs::write(staged_file.path(), b"v1")?;
    std::fs::write(target_file, b"")?;
    let snap = FileChangeSnapshot {
        path: target_file.to_path_buf(),
        existed: true,
        staged_pre_path: Some(staged_file.path().to_path_buf()),
        pre_size_bytes: Some(2),
        pre_mode: None,
        oversized: false,
        post_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
    };
    let guard = lock_unpoisoned(store);
    assert_eq!(
        guard.record_file_snapshots(session_id, "call-edit-1", &[snap])?,
        1
    );
    assert_eq!(guard.load_hydrated_active_messages(session_id)?.len(), 4);
    Ok(())
}

async fn read_rewind_response(
    harness: &mut TestHarness,
    request_id: u64,
) -> Result<(Value, Value)> {
    let mut rewound_update = None;
    let resp = loop {
        let frame = harness.read().await?;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame["params"]["update"]["sessionUpdate"] == "session_rewound"
        {
            rewound_update = Some(frame["params"]["update"].clone());
            continue;
        }
        if frame["id"] == request_id {
            break frame;
        }
    };
    Ok((rewound_update.expect("session_rewound update"), resp))
}

async fn read_compact_statuses(
    harness: &mut TestHarness,
    request_id: u64,
) -> Result<(Vec<String>, Value)> {
    let mut statuses = Vec::new();
    let resp = loop {
        let frame = harness.read().await?;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame["params"]["update"]["sessionUpdate"] == "compaction_update"
        {
            if let Some(status) = frame["params"]["update"]["status"].as_str() {
                statuses.push(status.to_owned());
            }
            continue;
        }
        if frame["id"] == request_id {
            break frame;
        }
    };
    Ok((statuses, resp))
}

struct GatedTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for GatedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gated_ro".to_owned(),
            description: "gated read-only tool".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::ok("gated done"))
    }
}

struct HangingSecondTurnWire {
    calls: AtomicUsize,
    btw_started: Arc<Notify>,
}

#[async_trait]
impl Wire for HangingSecondTurnWire {
    async fn stream(&self, _request: Request) -> Result<EventStream, ClientError> {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(Box::pin(stream::iter(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_gate".to_owned(),
                    name: "gated_ro".to_owned(),
                    arguments: json!({}),
                    thought_signature: None,
                    wire: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]))),
            1 => {
                self.btw_started.notify_one();
                Ok(Box::pin(stream::pending()))
            }
            _ => Ok(Box::pin(stream::iter(vec![
                Ok(ResponseEvent::TextDelta("main finished".to_owned())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]))),
        }
    }
}

struct DetachableTestTool {
    started: Arc<Notify>,
    detached: Arc<Notify>,
}

#[async_trait]
impl Tool for DetachableTestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_bg".to_owned(),
            description: "backgroundable test tool".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: true,
            subagent_only: false,
            display_arg: None,
        }
    }

    fn supports_background(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        ctx.detach.cancelled().await;
        self.detached.notify_one();
        Ok(ToolOutput::ok("promoted to background"))
    }
}
