//! Persistent session storage, replay, listing, resume, fork, close, and lease tests.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use ox_acp::{AcpSession, SessionHostConfig};
use ox_core::client::{ClientError, ResponseEvent, StopReason, Wire};
use ox_core::config::AttachmentsConfig;
use ox_core::message::Message;
use ox_core::session::{SessionArchiveFilter, SessionStore};
use ox_core::test_support::{
    ScriptedWire, TEST_MODEL, error_turn, events_turn, text_turn, tool_call_turn,
};
use ox_jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{
    NotifyingBlockingWire, TestHarness, TwoPhaseWire, make_agent, redact_session_id,
    send_prompt_and_read_reply, session_end_marker_hooks,
};

#[tokio::test]
async fn persistent_server_persists_turns_replays_on_session_load_and_continues() -> Result<()> {
    let dir = TempDir::new()?;
    let workdir = std::fs::canonicalize(dir.path())?;
    let file = workdir.join("note.txt");
    std::fs::write(&file, "hello from disk\n")?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let wire1 = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "note.txt" })),
        events_turn([
            ResponseEvent::ReasoningDelta {
                text: "checked file".to_owned(),
                signature: None,
                wire: None,
            },
            ResponseEvent::TextDelta("first answer".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]),
    ]));
    let mut harness1 = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire1) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );

    harness1.send_rpc(1, "initialize", None).await?;
    let init = harness1.read().await?;
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);

    let session_id = harness1.new_session(2).await?;
    let prompt_blocks = json!([
        { "type": "text", "text": "read note.txt" },
        { "type": "image", "data": "aW1n", "mimeType": "image/png" },
        { "type": "audio", "data": "YXVk", "mimeType": "audio/wav" },
        {
            "type": "resource",
            "resource": { "uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "cGRm" }
        },
    ]);
    harness1.send_prompt(3, &session_id, prompt_blocks).await?;

    // Drain tool_call, tool_call_update, agent_thought_chunk, agent_message_chunk, prompt response.
    for _ in 0..4 {
        assert_eq!(harness1.read().await?["method"], "session/update");
    }
    let done1 = harness1.read().await?;
    assert_eq!(done1["id"], 3);
    assert_eq!(done1["result"]["stopReason"], "end_turn");
    harness1.finish().await?;

    // Verify the session is visible to other frontends (TUI `/resume` and `ox sessions`).
    {
        let guard = store.lock().expect("lock store");
        let sessions = guard.list_sessions(SessionArchiveFilter::Active)?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, session_id);
        assert_eq!(sessions[0].model, TEST_MODEL);
        assert_eq!(sessions[0].working_dir, workdir.display().to_string());
        assert_eq!(guard.load_hydrated_active_messages(&session_id)?.len(), 4);
    }

    // Reconnect with a fresh Server sharing the same SessionStore and call session/load.
    let wire2 = Arc::new(ScriptedWire::from_turns([text_turn("second answer")]));
    let mut harness2 = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire2) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );

    harness2
        .send_rpc(1, "session/load", Some(json!({ "sessionId": "missing" })))
        .await?;
    assert_eq!(harness2.read().await?["error"]["code"], INVALID_PARAMS);

    let load_params = json!({ "sessionId": session_id, "cwd": dir.path(), "mcpServers": [] });
    harness2
        .send_rpc(2, "session/load", Some(load_params))
        .await?;

    let mut replayed = Vec::new();
    loop {
        let frame = harness2.read().await?;
        if frame.get("id").is_some() {
            assert_eq!(
                (&frame["id"], &frame["result"]["modes"]["currentModeId"]),
                (&json!(2), &json!("manual"))
            );
            assert!(frame["result"]["configOptions"].is_array());
            break;
        }
        replayed.push(redact_session_id(frame, &session_id));
    }
    assert_replayed_turn_frames(&replayed);
    _ = harness2
        .expect_available_commands_update(&session_id)
        .await?;
    let reply = send_prompt_and_read_reply(&mut harness2, 3, &session_id, "follow up", &[]).await?;
    assert_eq!(reply, "second answer");

    let recorded = wire2.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].messages.len(), 5);
    assert_eq!(recorded[0].messages[4], Message::user("follow up"));
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_hydrated_active_messages(&session_id)?
            .len(),
        6
    );

    harness2.finish().await
}

fn assert_replayed_turn_frames(replayed: &[Value]) {
    assert_eq!(replayed.len(), 8);
    assert_eq!(
        replayed[0]["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(
        replayed[0]["params"]["update"]["content"]["text"],
        "read note.txt"
    );
    assert_eq!(replayed[1]["params"]["update"]["content"]["type"], "image");
    assert_eq!(replayed[2]["params"]["update"]["content"]["type"], "audio");
    assert_eq!(
        replayed[3]["params"]["update"]["content"]["type"],
        "resource"
    );
    assert_eq!(
        replayed[4]["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    assert_eq!(replayed[4]["params"]["update"]["title"], "read: note.txt");
    assert_eq!(
        replayed[5]["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(replayed[5]["params"]["update"]["status"], "completed");
    assert_eq!(replayed[5]["params"]["update"]["title"], "read: note.txt");
    assert_eq!(
        replayed[6]["params"]["update"]["sessionUpdate"],
        "agent_thought_chunk"
    );
    assert_eq!(
        replayed[6]["params"]["update"]["content"]["text"],
        "checked file"
    );
    assert_eq!(
        replayed[7]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(
        replayed[7]["params"]["update"]["content"]["text"],
        "first answer"
    );
}

#[tokio::test]
async fn session_load_interoperates_with_preexisting_session_store_session() -> Result<()> {
    let dir = TempDir::new()?;
    let session_cwd = dir.path().join("tui-project");
    std::fs::create_dir(&session_cwd)?;

    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    {
        let guard = store.lock().expect("lock store");
        guard.create_session(
            "tui-session-1",
            "Interactive session",
            TEST_MODEL,
            &session_cwd.display().to_string(),
        )?;
        guard.append_message("tui-session-1", &Message::user("from tui"))?;
        guard.append_message("tui-session-1", &Message::assistant("tui reply"))?;
    }

    let seen_dirs = Arc::new(Mutex::new(Vec::new()));
    let seen_dirs_clone = Arc::clone(&seen_dirs);
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("acp continuation")]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
    let default_cwd = dir.path().to_path_buf();

    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));
    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        seen_dirs_clone
            .lock()
            .expect("lock dirs")
            .push(req.cwd.clone());
        Ok(AcpSession::new(make_agent(
            Arc::clone(&wire_dyn),
            req.cwd.unwrap_or_else(|| default_cwd.clone()),
        )))
    });

    harness
        .send_rpc(
            1,
            "session/load",
            Some(json!({ "sessionId": "tui-session-1" })),
        )
        .await?;
    let u1 = harness.read().await?;
    assert_eq!(
        u1["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(u1["params"]["update"]["content"]["text"], "from tui");
    let u2 = harness.read().await?;
    assert_eq!(
        u2["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(u2["params"]["update"]["content"]["text"], "tui reply");
    let resp = harness.read().await?;
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["modes"]["currentModeId"], "manual");
    assert!(resp["result"]["configOptions"].is_array());
    _ = harness
        .expect_available_commands_update("tui-session-1")
        .await?;

    assert_eq!(
        *seen_dirs.lock().expect("lock dirs"),
        vec![Some(std::fs::canonicalize(&session_cwd)?)]
    );

    harness
        .send_prompt(2, "tui-session-1", json!("next in acp"))
        .await?;
    _ = harness.read().await?;
    let done = harness.read().await?;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    let persisted = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages("tui-session-1")?;
    assert_eq!(
        persisted,
        vec![
            Message::user("from tui"),
            Message::assistant("tui reply"),
            Message::user("next in acp"),
            Message::assistant("acp continuation"),
        ]
    );

    harness.finish().await
}

#[tokio::test]
async fn session_cancel_persists_completed_turns_and_submitted_prompt_dropping_partial_stream()
-> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
    let wire = Arc::new(TwoPhaseWire {
        first_reply: Mutex::new(Some("completed reply".to_owned())),
        second_rx: Mutex::new(Some(event_rx)),
        third_reply: Mutex::new(Some("after cancel reply".to_owned())),
    });
    let mut harness =
        TestHarness::spawn_with_store(Arc::clone(&store), wire, dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;

    // Turn 1 completes normally.
    harness.send_prompt(2, &session_id, json!("turn 1")).await?;
    _ = harness.read().await?;
    let done1 = harness.read().await?;
    assert_eq!(done1["result"]["stopReason"], "end_turn");

    // Turn 2 streams partial text and is cancelled before completion.
    harness
        .send_prompt(3, &session_id, json!("turn 2 cancelled"))
        .await?;
    event_tx
        .send(ResponseEvent::TextDelta("partial incomplete".to_owned()))
        .await?;
    let chunk = harness.read().await?;
    assert_eq!(
        chunk["params"]["update"]["content"]["text"],
        "partial incomplete"
    );

    harness.send_cancel(4, &session_id).await?;
    let cancel_resp = harness.read().await?;
    assert_eq!(cancel_resp["id"], 4);
    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    // Persisted history matches TUI Esc: completed turn + submitted prompt, no partial assistant.
    let persisted = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&session_id)?;
    assert_eq!(
        persisted,
        vec![
            Message::user("turn 1"),
            Message::assistant("completed reply"),
            Message::user("turn 2 cancelled"),
        ]
    );

    // Follow-up prompt after cancel appends cleanly without duplicating the prior user prompt.
    harness
        .send_prompt(5, &session_id, json!("turn 3 follow up"))
        .await?;
    let chunk3 = harness.read().await?;
    assert_eq!(
        chunk3["params"]["update"]["content"]["text"],
        "after cancel reply"
    );
    let done3 = harness.read().await?;
    assert_eq!(done3["id"], 5);
    assert_eq!(done3["result"]["stopReason"], "end_turn");

    let persisted_after = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&session_id)?;
    assert_eq!(
        persisted_after,
        vec![
            Message::user("turn 1"),
            Message::assistant("completed reply"),
            Message::user("turn 2 cancelled"),
            Message::user("turn 3 follow up"),
            Message::assistant("after cancel reply"),
        ]
    );

    harness.finish().await
}

#[tokio::test]
async fn session_title_updates_from_first_prompt_and_preserves_on_follow_up() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first reply"),
        text_turn("second reply"),
        text_turn("long reply"),
    ]));
    let mut harness = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &session_id, json!("  fix   failing\n tests  "))
        .await?;
    _ = harness.read().await?;
    let done1 = harness.read().await?;
    assert_eq!(done1["result"]["stopReason"], "end_turn");

    let record = store
        .lock()
        .expect("lock store")
        .get_session(&session_id)?
        .expect("session should exist");
    assert_eq!(record.title, "fix failing tests");

    harness
        .send_prompt(3, &session_id, json!("follow up question"))
        .await?;
    _ = harness.read().await?;
    let done2 = harness.read().await?;
    assert_eq!(done2["result"]["stopReason"], "end_turn");

    let record_after = store
        .lock()
        .expect("lock store")
        .get_session(&session_id)?
        .expect("session should exist");
    assert_eq!(record_after.title, "fix failing tests");

    // Verify 60-character truncation with `...` matches CLI / TUI title derivation.
    let long_session_id = harness.new_session(4).await?;
    let long_prompt = "a".repeat(80);
    harness
        .send_prompt(5, &long_session_id, json!(long_prompt))
        .await?;
    _ = harness.read().await?;
    let done3 = harness.read().await?;
    assert_eq!(done3["result"]["stopReason"], "end_turn");

    let long_record = store
        .lock()
        .expect("lock store")
        .get_session(&long_session_id)?
        .expect("long session should exist");
    assert_eq!(long_record.title, format!("{}...", "a".repeat(60)));

    harness.finish().await
}

#[tokio::test]
async fn prompt_error_before_assistant_output_does_not_leave_dangling_user_message() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire = Arc::new(ScriptedWire::from_turns([
        error_turn(ClientError::StreamParse("transient failure".to_owned())),
        text_turn("recovered reply"),
    ]));
    let mut harness = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("retry me"))
        .await?;
    let err_resp = harness.read().await?;
    assert_eq!(err_resp["id"], 2);
    assert_eq!(err_resp["error"]["code"], INTERNAL_ERROR);

    {
        let guard = store.lock().expect("lock store");
        assert!(
            guard.load_hydrated_active_messages(&session_id)?.is_empty(),
            "failed turn before assistant output must not persist dangling user message"
        );
        let record = guard
            .get_session(&session_id)?
            .expect("session should exist");
        assert_eq!(record.title, "ACP session");
    }

    harness
        .send_prompt(3, &session_id, json!("retry me"))
        .await?;
    let chunk = harness.read().await?;
    assert_eq!(
        chunk["params"]["update"]["content"]["text"],
        "recovered reply"
    );
    let done = harness.read().await?;
    assert_eq!(done["id"], 3);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[1].messages,
        vec![Message::user("retry me")],
        "retried prompt must not send duplicate consecutive user messages"
    );

    {
        let guard = store.lock().expect("lock store");
        assert_eq!(
            guard.load_hydrated_active_messages(&session_id)?,
            vec![
                Message::user("retry me"),
                Message::assistant("recovered reply")
            ]
        );
        let record = guard
            .get_session(&session_id)?
            .expect("session should exist");
        assert_eq!(record.title, "retry me");
    }

    harness.finish().await
}

#[tokio::test]
async fn session_capabilities_and_ephemeral_gating() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("unused")]));
    let mut ephemeral = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

    ephemeral.send_rpc(1, "initialize", None).await?;
    let init = ephemeral.read().await?;
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], false);
    assert_eq!(
        init["result"]["agentCapabilities"]["sessionCapabilities"],
        json!({ "close": {} })
    );

    for (id, method, params) in [
        (
            2,
            "session/load",
            Some(json!({ "sessionId": "s-1", "cwd": dir.path() })),
        ),
        (3, "session/list", Some(json!({}))),
        (4, "session/resume", Some(json!({ "sessionId": "s-1" }))),
        (5, "session/fork", Some(json!({ "sessionId": "s-1" }))),
    ] {
        ephemeral.send_rpc(id, method, params).await?;
        let resp = ephemeral.read().await?;
        assert_eq!(resp["id"], id);
        assert_eq!(resp["error"]["code"], METHOD_NOT_FOUND, "method {method}");
    }
    ephemeral.finish().await?;

    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire2 = Arc::new(ScriptedWire::from_turns([text_turn("unused")]));
    let mut persistent = TestHarness::spawn_with_store(store, wire2, dir.path().to_path_buf());

    persistent.send_rpc(1, "initialize", None).await?;
    let init = persistent.read().await?;
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        init["result"]["agentCapabilities"]["sessionCapabilities"],
        json!({
            "list": {},
            "resume": {},
            "fork": {},
            "close": {},
        })
    );

    persistent.finish().await
}

#[tokio::test]
async fn session_list_paginates_filters_cwd_and_rejects_malformed_cursor() -> Result<()> {
    let dir = TempDir::new()?;
    let dir_a = dir.path().join("project-a");
    let dir_b = dir.path().join("project-b");
    std::fs::create_dir(&dir_a)?;
    std::fs::create_dir(&dir_b)?;
    let canonical_a = std::fs::canonicalize(&dir_a)?;
    let canonical_b = std::fs::canonicalize(&dir_b)?;
    let link_a = dir.path().join("link-a");
    std::os::unix::fs::symlink(&dir_a, &link_a)?;

    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    {
        let guard = store.lock().expect("lock store");
        for i in 0..55 {
            let id = format!("session-{i:03}");
            let title = if i == 0 {
                String::new()
            } else {
                format!("Session {i}")
            };
            let cwd = if i < 10 {
                canonical_a.display().to_string()
            } else {
                canonical_b.display().to_string()
            };
            guard.create_session(&id, &title, TEST_MODEL, &cwd)?;
        }
    }

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("unused")]));
    let mut harness = TestHarness::spawn_with_store(Arc::clone(&store), wire, canonical_a.clone());

    harness.send_rpc(1, "session/list", None).await?;
    let page1 = harness.read().await?;
    assert_eq!(page1["id"], 1);
    let sessions1 = page1["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions1.len(), 50);
    let cursor = page1["result"]["nextCursor"]
        .as_str()
        .expect("nextCursor on page 1")
        .to_owned();
    for item in sessions1 {
        let updated_at = item["updatedAt"].as_str().expect("RFC 3339 updatedAt");
        assert!(
            updated_at.ends_with('Z'),
            "expected UTC RFC 3339 timestamp, got {updated_at}"
        );
    }

    harness
        .send_rpc(2, "session/list", Some(json!({ "cursor": cursor })))
        .await?;
    let page2 = harness.read().await?;
    assert_eq!(page2["id"], 2);
    let sessions2 = page2["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions2.len(), 5);
    assert!(page2["result"].get("nextCursor").is_none());

    let mut all_ids: Vec<&str> = sessions1
        .iter()
        .chain(sessions2.iter())
        .map(|s| s["sessionId"].as_str().expect("sessionId"))
        .collect();
    all_ids.sort_unstable();
    all_ids.dedup();
    assert_eq!(all_ids.len(), 55);

    let empty_title_item = sessions1
        .iter()
        .chain(sessions2.iter())
        .find(|s| s["sessionId"] == "session-000")
        .expect("session-000 present");
    assert!(
        empty_title_item.get("title").is_none(),
        "empty title should be omitted"
    );

    harness
        .send_rpc(3, "session/list", Some(json!({ "cwd": link_a })))
        .await?;
    let filtered = harness.read().await?;
    assert_eq!(filtered["id"], 3);
    let filtered_sessions = filtered["result"]["sessions"]
        .as_array()
        .expect("filtered sessions");
    assert_eq!(filtered_sessions.len(), 10);
    assert!(filtered["result"].get("nextCursor").is_none());
    for item in filtered_sessions {
        assert_eq!(item["cwd"], canonical_a.display().to_string());
    }

    harness
        .send_rpc(4, "session/list", Some(json!({ "cursor": "!!!bad!!!" })))
        .await?;
    let bad_cursor = harness.read().await?;
    assert_eq!(bad_cursor["id"], 4);
    assert_eq!(bad_cursor["error"]["code"], INVALID_PARAMS);

    harness.finish().await
}

#[tokio::test]
async fn session_list_matches_symlink_and_canonical_cwd_across_new_fork_and_legacy_rows()
-> Result<()> {
    let dir = TempDir::new()?;
    let real_a = dir.path().join("real-a");
    let real_b = dir.path().join("real-b");
    std::fs::create_dir(&real_a)?;
    std::fs::create_dir(&real_b)?;
    let link_a = dir.path().join("link-a");
    let link_b = dir.path().join("link-b");
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    // Create the legacy row before creating the symlink so it stores the raw unresolved path.
    store.lock().expect("lock store").create_session(
        "legacy-raw-link",
        "Legacy",
        TEST_MODEL,
        &link_a.display().to_string(),
    )?;
    std::os::unix::fs::symlink(&real_a, &link_a)?;
    std::os::unix::fs::symlink(&real_b, &link_b)?;
    let canonical_a = std::fs::canonicalize(&real_a)?;
    let canonical_b = std::fs::canonicalize(&real_b)?;

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("unused")]));
    let mut harness = TestHarness::spawn_with_store(Arc::clone(&store), wire, link_a.clone());

    harness
        .send_rpc(1, "session/new", Some(json!({ "cwd": link_a })))
        .await?;
    let created_id = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("created sessionId")
        .to_owned();
    _ = harness
        .expect_available_commands_update(&created_id)
        .await?;

    harness
        .send_rpc(
            2,
            "session/fork",
            Some(json!({ "sessionId": created_id, "cwd": link_b })),
        )
        .await?;
    let forked_id = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();
    _ = harness.expect_available_commands_update(&forked_id).await?;

    harness
        .send_rpc(3, "session/list", Some(json!({ "cwd": link_a })))
        .await?;
    let list_a_link = harness.read().await?;
    let mut ids_a_link: Vec<&str> = list_a_link["result"]["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|s| s["sessionId"].as_str().expect("sessionId"))
        .collect();
    ids_a_link.sort_unstable();
    let mut expected_a = vec![created_id.as_str(), "legacy-raw-link"];
    expected_a.sort_unstable();
    assert_eq!(ids_a_link, expected_a);

    harness
        .send_rpc(4, "session/list", Some(json!({ "cwd": canonical_a })))
        .await?;
    let list_a_canon = harness.read().await?;
    let ids_a_canon: Vec<&str> = list_a_canon["result"]["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|s| s["sessionId"].as_str().expect("sessionId"))
        .collect();
    assert_eq!(ids_a_canon, vec![created_id.as_str()]);

    for (id, query_cwd) in [(5, &link_b), (6, &canonical_b)] {
        harness
            .send_rpc(id, "session/list", Some(json!({ "cwd": query_cwd })))
            .await?;
        let resp = harness.read().await?;
        let ids: Vec<&str> = resp["result"]["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .map(|s| s["sessionId"].as_str().expect("sessionId"))
            .collect();
        assert_eq!(ids, vec![forked_id.as_str()]);
    }

    harness.finish().await
}

#[tokio::test]
async fn session_resume_restores_history_without_replay_and_persists_followup() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let wire1 = Arc::new(ScriptedWire::from_turns([text_turn("first answer")]));
    let mut harness1 = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire1) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );
    let session_id = harness1.new_session(1).await?;
    harness1
        .send_prompt(2, &session_id, json!("initial question"))
        .await?;
    assert_eq!(
        harness1.read().await?["params"]["update"]["content"]["text"],
        "first answer"
    );
    assert_eq!(harness1.read().await?["result"]["stopReason"], "end_turn");
    harness1.finish().await?;

    let wire2 = Arc::new(ScriptedWire::from_turns([text_turn("resumed answer")]));
    let mut harness2 = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire2) as Arc<dyn Wire>,
        dir.path().to_path_buf(),
    );

    harness2
        .send_rpc(
            1,
            "session/resume",
            Some(json!({ "sessionId": session_id, "cwd": dir.path() })),
        )
        .await?;
    let resumed = harness2.read().await?;
    assert_eq!(
        resumed["id"], 1,
        "session/resume must respond directly without replaying session/update history"
    );
    assert_eq!(resumed["result"]["modes"]["currentModeId"], "manual");
    assert!(resumed["result"]["configOptions"].is_array());
    _ = harness2
        .expect_available_commands_update(&session_id)
        .await?;

    harness2
        .send_prompt(2, &session_id, json!("follow up"))
        .await?;
    assert_eq!(
        harness2.read().await?["params"]["update"]["content"]["text"],
        "resumed answer"
    );
    let done = harness2.read().await?;
    assert_eq!(done["id"], 2);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    let recorded = wire2.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].messages.len(), 3);
    assert_eq!(recorded[0].messages[0], Message::user("initial question"));
    assert_eq!(recorded[0].messages[1], Message::assistant("first answer"));
    assert_eq!(recorded[0].messages[2], Message::user("follow up"));

    {
        let guard = store.lock().expect("lock store");
        let stored = guard.load_hydrated_active_messages(&session_id)?;
        assert_eq!(stored.len(), 4);
        assert_eq!(stored[3], Message::assistant("resumed answer"));
    }

    harness2
        .send_rpc(3, "session/resume", Some(json!({ "sessionId": "missing" })))
        .await?;
    assert_eq!(harness2.read().await?["error"]["code"], INVALID_PARAMS);

    harness2.finish().await
}

#[tokio::test]
async fn session_fork_diverges_preserves_lineage_and_rolls_back_on_factory_error() -> Result<()> {
    let dir = TempDir::new()?;
    let dir_a = dir.path().join("dir-a");
    let dir_b = dir.path().join("dir-b");
    std::fs::create_dir(&dir_a)?;
    std::fs::create_dir(&dir_b)?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("base reply"),
        text_turn("fork reply"),
        text_turn("source reply"),
    ]));
    let mut harness = TestHarness::spawn_with_store(
        Arc::clone(&store),
        Arc::clone(&wire) as Arc<dyn Wire>,
        dir_a.clone(),
    );

    let source_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &source_id, json!("base prompt"))
        .await?;
    _ = harness.read().await?;
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    harness
        .send_rpc(
            3,
            "session/fork",
            Some(json!({ "sessionId": source_id, "cwd": dir_b })),
        )
        .await?;
    let fork_resp = harness.read().await?;
    assert_eq!(fork_resp["id"], 3);
    let forked_id = fork_resp["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();
    assert_ne!(forked_id, source_id);
    assert_eq!(fork_resp["result"]["modes"]["currentModeId"], "manual");
    assert!(fork_resp["result"]["configOptions"].is_array());
    _ = harness.expect_available_commands_update(&forked_id).await?;

    {
        let guard = store.lock().expect("lock store");
        let forked_rec = guard
            .get_session(&forked_id)?
            .expect("forked record persisted");
        assert_eq!(
            forked_rec.parent_session_id.as_deref(),
            Some(source_id.as_str())
        );
        assert_eq!(forked_rec.forked_from_seq, Some(1));
        assert_eq!(
            forked_rec.working_dir,
            std::fs::canonicalize(&dir_b)?.display().to_string()
        );
    }

    harness
        .send_prompt(4, &forked_id, json!("fork prompt"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "fork reply"
    );
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    harness
        .send_prompt(5, &source_id, json!("source prompt"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "source reply"
    );
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[1].messages.len(), 3);
    assert_eq!(recorded[1].messages[2], Message::user("fork prompt"));
    assert_eq!(recorded[2].messages.len(), 3);
    assert_eq!(recorded[2].messages[2], Message::user("source prompt"));

    harness
        .send_rpc(6, "session/fork", Some(json!({ "sessionId": "missing" })))
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);
    harness.finish().await?;

    assert_fork_rolls_back_on_factory_error(&store, &source_id).await
}

async fn assert_fork_rolls_back_on_factory_error(
    store: &Arc<Mutex<SessionStore>>,
    source_id: &str,
) -> Result<()> {
    let active = SessionArchiveFilter::Active;
    let count_before = store
        .lock()
        .expect("lock store")
        .list_sessions(active)?
        .len();
    let mut failing_config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    failing_config.session_store = Some(Arc::clone(store));
    let mut failing_harness =
        TestHarness::spawn_with_config(failing_config, |_req| Err(anyhow!("factory unavailable")));
    failing_harness
        .send_rpc(1, "session/fork", Some(json!({ "sessionId": source_id })))
        .await?;
    let err = failing_harness.read().await?;
    assert_eq!(err["id"], 1);
    assert_eq!(err["error"]["code"], INTERNAL_ERROR);
    let count_after = store
        .lock()
        .expect("lock store")
        .list_sessions(active)?
        .len();
    assert_eq!(
        count_after, count_before,
        "failed factory during session/fork must roll back the forked SQLite row"
    );

    failing_harness.finish().await
}

#[tokio::test]
async fn session_close_idle_runs_session_end_hook_evicts_and_keeps_db() -> Result<()> {
    let dir = TempDir::new()?;
    let marker = dir.path().join("idle_session_end.log");
    let marker_for_hook = marker.clone();
    let default_cwd = dir.path().to_path_buf();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first reply"),
        text_turn("after resume"),
    ]));
    let wire_clone = Arc::clone(&wire) as Arc<dyn Wire>;

    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));
    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let hooks = session_end_marker_hooks(&marker_for_hook);
        Ok(AcpSession::new(
            make_agent(
                Arc::clone(&wire_clone),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )
            .with_hooks(hooks),
        ))
    });

    let session_id = harness.new_session(1).await?;
    harness.send_prompt(2, &session_id, json!("hello")).await?;
    _ = harness.read().await?;
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    std::fs::write(&marker, "")?;

    harness
        .send_rpc(3, "session/close", Some(json!({ "sessionId": session_id })))
        .await?;
    let closed = harness.read().await?;
    assert_eq!(closed["id"], 3);
    assert_eq!(
        closed["result"],
        json!({ "closed": true, "detached": false, "remainingClients": 0 })
    );
    assert_eq!(
        std::fs::read_to_string(&marker)?,
        "ended\n",
        "idle session/close should run SessionEnd hooks once"
    );

    harness
        .send_prompt(4, &session_id, json!("after close"))
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(5, "session/close", Some(json!({ "sessionId": session_id })))
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    {
        let guard = store.lock().expect("lock store");
        assert!(guard.get_session(&session_id)?.is_some());
        assert_eq!(guard.load_hydrated_active_messages(&session_id)?.len(), 2);
    }

    harness
        .send_rpc(
            6,
            "session/resume",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    let resumed = harness.read().await?;
    assert_eq!(resumed["id"], 6);
    assert!(resumed["result"].is_object());

    harness.finish().await
}

#[tokio::test]
async fn session_close_in_flight_cancels_prompt_fires_session_end_once_and_keeps_server_alive()
-> Result<()> {
    let dir = TempDir::new()?;
    let marker = dir.path().join("in_flight_session_end.log");
    let marker_for_hook = marker.clone();
    let default_cwd = dir.path().to_path_buf();
    let wire_entered = Arc::new(tokio::sync::Notify::new());
    let wire_entered_clone = Arc::clone(&wire_entered);

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let hooks = session_end_marker_hooks(&marker_for_hook);
        Ok(AcpSession::new(
            make_agent(
                Arc::new(NotifyingBlockingWire(Arc::clone(&wire_entered_clone))),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )
            .with_hooks(hooks),
        ))
    });

    let session_1 = harness.new_session(1).await?;
    let session_2 = harness.new_session(2).await?;

    harness.send_prompt(3, &session_1, json!("hang")).await?;
    wire_entered.notified().await;

    harness
        .send_rpc(4, "session/close", Some(json!({ "sessionId": session_2 })))
        .await?;
    let close_2 = harness.read().await?;
    assert_eq!(close_2["id"], 4);
    assert_eq!(
        close_2["result"],
        json!({ "closed": true, "detached": false, "remainingClients": 0 })
    );
    assert_eq!(
        std::fs::read_to_string(&marker)?,
        "ended\n",
        "closing idle session_2 while session_1 is busy must fire SessionEnd once"
    );

    harness
        .send_rpc(5, "session/close", Some(json!({ "sessionId": session_1 })))
        .await?;
    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    let close_resp = harness.read().await?;
    assert_eq!(close_resp["id"], 5);
    assert_eq!(
        close_resp["result"],
        json!({ "closed": true, "detached": false, "remainingClients": 0 })
    );

    assert_eq!(
        std::fs::read_to_string(&marker)?,
        "ended\nended\n",
        "in-flight session/close must fire SessionEnd exactly once for session_1"
    );

    harness
        .send_prompt(6, &session_1, json!("after close"))
        .await?;
    let evicted = harness.read().await?;
    assert_eq!(evicted["id"], 6);
    assert_eq!(evicted["error"]["code"], INVALID_PARAMS);

    harness.send_rpc(8, "shutdown", None).await?;
    let shutdown = harness.read().await?;
    assert_eq!(shutdown["id"], 8);
    assert_eq!(shutdown["result"], json!({}));

    harness.finish().await
}

#[tokio::test]
async fn multi_session_leases_track_new_fork_close_and_load_independently() -> Result<()> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("sessions.db");
    let lease_dir = ox_core::session::SessionLeaseDir::for_db(&db_path);
    let store = Arc::new(Mutex::new(SessionStore::open(&db_path)?));

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("unused")]));
    let mut harness =
        TestHarness::spawn_with_store(Arc::clone(&store), wire, dir.path().to_path_buf());

    let session_a = harness.new_session(1).await?;
    harness
        .send_rpc(2, "session/fork", Some(json!({ "sessionId": session_a })))
        .await?;
    let session_b = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();
    _ = harness.expect_available_commands_update(&session_b).await?;

    let live = lease_dir.probe_live_readonly()?;
    assert!(live.contains(&session_a));
    assert!(live.contains(&session_b));

    harness
        .send_rpc(3, "session/close", Some(json!({ "sessionId": session_a })))
        .await?;
    let close_resp = harness.read().await?;
    assert_eq!(close_resp["id"], 3);

    // Closing session A releases A's lease before responding while keeping session B leased.
    let live = lease_dir.probe_live_readonly()?;
    assert!(
        !live.contains(&session_a),
        "closed session A should release its lease before responding"
    );
    assert!(
        live.contains(&session_b),
        "closing session A must not drop session B's lease"
    );

    // Reloading session A re-acquires its lease alongside session B.
    harness
        .send_rpc(4, "session/load", Some(json!({ "sessionId": session_a })))
        .await?;
    let load_resp = harness.read().await?;
    assert_eq!(load_resp["id"], 4);
    _ = harness.expect_available_commands_update(&session_a).await?;

    let live = lease_dir.probe_live_readonly()?;
    assert!(live.contains(&session_a));
    assert!(live.contains(&session_b));

    harness.finish().await?;

    let live_after_shutdown = lease_dir.probe_live_readonly()?;
    assert!(
        live_after_shutdown.is_empty(),
        "server shutdown should release all session leases"
    );
    Ok(())
}
