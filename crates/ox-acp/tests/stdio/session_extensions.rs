//! Integration tests for additive private `_session/*` RPCs and `session/fork` `readOnly`.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use ox_acp::{AcpServerConfig, AcpSession};
use ox_core::agent::AgentConfig;
use ox_core::client::Wire;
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

fn seed_file_snapshot(
    store: &Mutex<SessionStore>,
    session_id: &str,
    target_file: &std::path::Path,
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
    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));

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

    // Rewind before active user turn 1 (keeps turn 0 user + assistant).
    harness
        .send_rpc(
            5,
            "_session/rewind",
            Some(json!({ "sessionId": session_id, "turnIndex": 1 })),
        )
        .await?;

    let mut saw_rewound_update = false;
    let rewind_resp = loop {
        let frame = harness.read().await?;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame["params"]["update"]["sessionUpdate"] == "session_rewound"
        {
            saw_rewound_update = true;
            assert_eq!(frame["params"]["update"]["turnIndex"], 1);
            assert_eq!(frame["params"]["update"]["messageCount"], 2);
            continue;
        }
        if frame["id"] == 5 {
            break frame;
        }
    };
    assert!(saw_rewound_update);
    assert_eq!(rewind_resp["result"]["turnIndex"], 1);
    assert_eq!(rewind_resp["result"]["messageCount"], 2);
    assert_eq!(
        rewind_resp["result"]["messages"]
            .as_array()
            .expect("messages array")
            .len(),
        2
    );
    assert_eq!(std::fs::read(&target_file)?, b"v1");

    // Verify SQLite persisted the rewind.
    {
        let guard = lock_unpoisoned(&store);
        let persisted = guard.load_hydrated_active_messages(&session_id)?;
        assert_eq!(persisted.len(), 2);
    }

    // Invalid turnIndex returns INVALID_PARAMS.
    harness
        .send_rpc(
            6,
            "_session/rewind",
            Some(json!({ "sessionId": session_id, "turnIndex": 99 })),
        )
        .await?;
    let invalid_turn = harness.read().await?;
    assert_eq!(invalid_turn["id"], 6);
    assert_eq!(invalid_turn["error"]["code"], INVALID_PARAMS);

    // Unknown sessionId returns INVALID_PARAMS.
    harness
        .send_rpc(
            7,
            "_session/rewind",
            Some(json!({ "sessionId": "missing-session", "turnIndex": 0 })),
        )
        .await?;
    let missing_resp = harness.read().await?;
    assert_eq!(missing_resp["id"], 7);
    assert_eq!(missing_resp["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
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

    // Empty session resolves with compacted = false (nothing_to_compact).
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

    // Populate two turns, then compact with focus.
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

    // Unknown sessionId returns INVALID_PARAMS.
    harness
        .send_rpc(7, "_session/compact", Some(json!({ "sessionId": "nope" })))
        .await?;
    let unknown = harness.read().await?;
    assert_eq!(unknown["id"], 7);
    assert_eq!(unknown["error"]["code"], INVALID_PARAMS);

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
    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));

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

    // Verify SQLite was NOT modified by `_session/btw`.
    let after_count = lock_unpoisoned(&store)
        .load_hydrated_active_messages(&session_id)?
        .len();
    assert_eq!(after_count, before_count);

    // Validation errors: empty prompt, empty btwId, unknown sessionId.
    harness
        .send_rpc(
            5,
            "_session/btw",
            Some(json!({ "sessionId": session_id, "prompt": "   ", "btwId": "btw-1" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            6,
            "_session/btw",
            Some(json!({ "sessionId": session_id, "prompt": "hi", "btwId": "" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            7,
            "_session/btw",
            Some(json!({ "sessionId": "missing", "prompt": "hi", "btwId": "btw-1" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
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

    // Idle session returns detached = false.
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

    // Unknown session returns INVALID_PARAMS.
    harness
        .send_rpc(
            3,
            "_session/detach_task",
            Some(json!({ "sessionId": "missing" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    // Start a prompt that runs `slow_bg`, then send `_session/detach_task` while active.
    harness
        .send_prompt(4, &session_id, json!("run slow_bg"))
        .await?;
    started.notified().await;

    // Also verify rewind is rejected while a turn is active.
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
    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));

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

    // `_session/context_metadata` returns serialized AgentContextMetadata.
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

    // Unknown sessionId returns INVALID_PARAMS.
    harness
        .send_rpc(
            3,
            "_session/context_metadata",
            Some(json!({ "sessionId": "missing" })),
        )
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    // Run one turn on source session, then fork with `readOnly: true`.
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

    // Context metadata on the read-only fork reports only the 1 read-only tool.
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

    // Sending a prompt on the read-only fork exposes only `read` (not `write`) to the wire.
    _ = send_prompt_and_read_reply(&mut harness, 7, &forked_id, "inspect", &[]).await?;
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    let forked_tool_names: Vec<&str> = recorded[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(forked_tool_names, vec!["read"]);

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
}
