//! End-to-end duplex-stream tests for the `ox-acp` JSON-RPC 2.0 stdio server.

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::stream;
use insta::assert_json_snapshot;
use ox_acp::{AcpSession, serve_stdio};
use ox_core::agent::Agent;
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use ox_core::config::AttachmentsConfig;
use ox_core::message::{AttachmentSource, ContentBlock, Role};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, error_turn, events_turn, text_turn, tool_call_turn,
};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWriteExt as _, BufReader, DuplexStream, ReadBuf, duplex};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[tokio::test]
async fn initialize_session_prompt_and_shutdown_over_duplex() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        ResponseEvent::ReasoningDelta {
            text: "plan".to_owned(),
            signature: None,
        },
        ResponseEvent::TextDelta("hello ".to_owned()),
        ResponseEvent::TextDelta("world".to_owned()),
        ResponseEvent::Done(StopReason::EndTurn),
    ])]));
    let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "ox");

    harness.send_rpc(2, "session/new", Some(json!({}))).await?;
    let created = harness.read().await?;
    assert_eq!(created["result"]["sessionId"], "session-1");

    harness
        .send_prompt(
            3,
            "session-1",
            json!([{ "type": "text", "text": "say hi" }]),
        )
        .await?;
    let turn_frames = vec![
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
    ];
    assert_json_snapshot!(turn_frames, @r#"
    [
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "content": {
              "text": "plan",
              "type": "text"
            },
            "sessionUpdate": "agent_thought_chunk"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "content": {
              "text": "hello ",
              "type": "text"
            },
            "sessionUpdate": "agent_message_chunk"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "content": {
              "text": "world",
              "type": "text"
            },
            "sessionUpdate": "agent_message_chunk"
          }
        }
      },
      {
        "id": 3,
        "jsonrpc": "2.0",
        "result": {
          "stopReason": "end_turn"
        }
      }
    ]
    "#);

    harness.send_rpc(4, "shutdown", None).await?;
    let shutdown = harness.read().await?;
    assert_eq!(shutdown["id"], 4);
    assert_eq!(shutdown["result"], json!({}));

    harness.finish().await
}

#[tokio::test]
async fn session_new_caches_agent_setup_forwards_cwd_and_preserves_history() -> Result<()> {
    let dir = TempDir::new()?;
    let session_cwd = dir.path().join("workspace");
    std::fs::create_dir(&session_cwd)?;

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first reply"),
        text_turn("second reply"),
    ]));
    let seen_dirs = Arc::new(Mutex::new(Vec::new()));
    let seen_dirs_clone = Arc::clone(&seen_dirs);
    let wire_clone = Arc::clone(&wire) as Arc<dyn Wire>;
    let default_cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |cwd| {
        seen_dirs_clone.lock().expect("lock dirs").push(cwd.clone());
        Ok(AcpSession::new(make_agent(
            Arc::clone(&wire_clone),
            cwd.unwrap_or_else(|| default_cwd.clone()),
        )))
    });

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": null,
        }))
        .await?;
    let null_session = harness.read().await?;
    assert_eq!(null_session["id"], 1);
    assert_eq!(null_session["result"]["sessionId"], "session-1");

    harness
        .send_rpc(2, "session/new", Some(json!({ "cwd": session_cwd })))
        .await?;
    let cwd_session = harness.read().await?;
    assert_eq!(cwd_session["result"]["sessionId"], "session-2");

    harness.send_prompt(3, "session-2", json!("turn 1")).await?;
    _ = harness.read().await?;
    let first_done = harness.read().await?;
    assert_eq!(first_done["result"]["stopReason"], "end_turn");

    harness.send_prompt(4, "session-2", json!("turn 2")).await?;
    _ = harness.read().await?;
    let second_done = harness.read().await?;
    assert_eq!(second_done["result"]["stopReason"], "end_turn");

    assert_eq!(
        *seen_dirs.lock().expect("lock dirs"),
        vec![None, Some(session_cwd)]
    );

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].messages.len(), 1);
    assert_eq!(recorded[1].messages.len(), 3);
    assert_eq!(recorded[1].messages[0].role, Role::User);
    assert_eq!(
        recorded[1].messages[0].content,
        vec![ContentBlock::Text {
            text: "turn 1".to_owned(),
        }]
    );
    assert_eq!(recorded[1].messages[1].role, Role::Assistant);
    assert_eq!(
        recorded[1].messages[1].content,
        vec![ContentBlock::Text {
            text: "first reply".to_owned(),
        }]
    );
    assert_eq!(recorded[1].messages[2].role, Role::User);
    assert_eq!(
        recorded[1].messages[2].content,
        vec![ContentBlock::Text {
            text: "turn 2".to_owned(),
        }]
    );

    harness.finish().await
}

#[tokio::test]
async fn alternating_prompts_across_sessions_runs_session_activation_hook() -> Result<()> {
    let dir_a = TempDir::new()?;
    let dir_b = TempDir::new()?;
    let active_dirs = Arc::new(Mutex::new(Vec::new()));
    let active_dirs_clone = Arc::clone(&active_dirs);
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("a1"),
        text_turn("b1"),
        text_turn("a2"),
    ]));
    let wire_clone = Arc::clone(&wire) as Arc<dyn Wire>;
    let default_cwd = dir_a.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |cwd| {
        let resolved = cwd.unwrap_or_else(|| default_cwd.clone());
        let recorded = Arc::clone(&active_dirs_clone);
        let hook_dir = resolved.clone();
        Ok(
            AcpSession::new(make_agent(Arc::clone(&wire_clone), resolved)).with_on_prompt(
                move || {
                    recorded.lock().expect("lock dirs").push(hook_dir.clone());
                },
            ),
        )
    });

    harness
        .send_rpc(1, "session/new", Some(json!({ "cwd": dir_a.path() })))
        .await?;
    let session_a = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("session_a")
        .to_owned();

    harness
        .send_rpc(2, "session/new", Some(json!({ "cwd": dir_b.path() })))
        .await?;
    let session_b = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("session_b")
        .to_owned();

    for (id, sid, prompt) in [
        (3, session_a.as_str(), "from a"),
        (4, session_b.as_str(), "from b"),
        (5, session_a.as_str(), "back to a"),
    ] {
        harness.send_prompt(id, sid, json!(prompt)).await?;
        _ = harness.read().await?;
        let done = harness.read().await?;
        assert_eq!(done["id"], id);
        assert_eq!(done["result"]["stopReason"], "end_turn");
    }

    assert_eq!(
        *active_dirs.lock().expect("lock dirs"),
        vec![
            dir_a.path().to_path_buf(),
            dir_b.path().to_path_buf(),
            dir_a.path().to_path_buf(),
        ]
    );

    harness.finish().await
}

#[tokio::test]
async fn streams_tool_call_and_tool_result_updates() -> Result<()> {
    let dir = TempDir::new()?;
    let file = dir.path().join("note.txt");
    std::fs::write(&file, "hello from disk\n")?;

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "note.txt" })),
        events_turn([
            ResponseEvent::TextDelta("read it".to_owned()),
            ResponseEvent::Done(StopReason::MaxTokens),
        ]),
    ]));
    let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("read note.txt"))
        .await?;

    let frames = vec![
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
    ];
    assert_json_snapshot!(frames, @r#"
    [
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "rawInput": {
              "path": "note.txt"
            },
            "sessionUpdate": "tool_call",
            "status": "in_progress",
            "title": "read",
            "toolCallId": "call_1"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "rawOutput": "hello from disk\n",
            "sessionUpdate": "tool_call_update",
            "status": "completed",
            "title": "read",
            "toolCallId": "call_1"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "session-1",
          "update": {
            "content": {
              "text": "read it",
              "type": "text"
            },
            "sessionUpdate": "agent_message_chunk"
          }
        }
      },
      {
        "id": 2,
        "jsonrpc": "2.0",
        "result": {
          "stopReason": "max_tokens"
        }
      }
    ]
    "#);

    harness.finish().await
}

#[tokio::test]
async fn streams_tool_error_as_failed_and_reports_max_turn_requests() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([tool_call_turn(
        "call_err",
        "read",
        json!({}),
    )]));

    let mut harness = TestHarness::spawn_with_factory(move |cwd| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubReadTool));
        Ok(AcpSession::new(
            AgentTestBuilder::new(cwd.unwrap_or_else(|| default_cwd.clone()))
                .wire(Arc::clone(&wire))
                .tools(tools)
                .max_turns(1)
                .build(),
        ))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("read missing"))
        .await?;

    let start = harness.read().await?;
    assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(start["params"]["update"]["toolCallId"], "call_err");

    let failed = harness.read().await?;
    assert_eq!(
        failed["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(failed["params"]["update"]["status"], "failed");
    assert!(
        failed["params"]["update"]["rawOutput"]
            .as_str()
            .expect("rawOutput string")
            .contains("missing path")
    );

    let done = harness.read().await?;
    assert_eq!(done["id"], 2);
    assert_eq!(done["result"]["stopReason"], "max_turn_requests");

    harness.finish().await
}

#[tokio::test]
async fn multimodal_prompt_blocks_convert_and_reject_invalid_inputs() -> Result<()> {
    let dir = TempDir::new()?;
    let png_path = dir.path().join("chart.png");
    std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n")?;

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("seen")]));
    let mut harness =
        TestHarness::spawn_with_wire(Arc::clone(&wire) as Arc<dyn Wire>, dir.path().to_path_buf());

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(
        init["result"]["capabilities"]["promptCapabilities"],
        json!({
            "embeddedContext": true,
            "image": true,
            "audio": true,
        })
    );

    let session_id = harness.new_session(2).await?;

    for (id, block) in [
        (
            3,
            json!({ "type": "resource", "resource": { "uri": "file:///a.txt" } }),
        ),
        (
            4,
            json!({ "type": "resource_link", "uri": "https://example.com/a.png" }),
        ),
        (
            5,
            json!({ "type": "resource_link", "uri": "file://remotehost/a.png" }),
        ),
    ] {
        harness.send_prompt(id, &session_id, json!([block])).await?;
        let err_resp = harness.read().await?;
        assert_eq!(err_resp["error"]["code"], INVALID_PARAMS);
    }

    let file_uri = format!("file://{}", png_path.display());
    harness
        .send_prompt(
            6,
            &session_id,
            json!([
                { "type": "text", "text": "inspect" },
                { "type": "image", "data": "aW1n", "mimeType": "image/png" },
                { "type": "audio", "data": "YXVk", "mimeType": "audio/wav" },
                { "type": "resource", "resource": { "uri": "file:///note.md", "text": "ctx" } },
                { "type": "resource", "resource": { "uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "cGRm" } },
                { "type": "resource_link", "uri": file_uri },
            ]),
        )
        .await?;
    _ = harness.read().await?;
    let ok_resp = harness.read().await?;
    assert_eq!(ok_resp["id"], 6);
    assert_eq!(ok_resp["result"]["stopReason"], "end_turn");

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].messages.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![
            ContentBlock::Text {
                text: "inspect".to_owned(),
            },
            ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: None,
                source: AttachmentSource::Base64 {
                    data: "aW1n".to_owned(),
                },
            },
            ContentBlock::Attachment {
                media_type: "audio/wav".to_owned(),
                filename: None,
                source: AttachmentSource::Base64 {
                    data: "YXVk".to_owned(),
                },
            },
            ContentBlock::Text {
                text: "ctx".to_owned(),
            },
            ContentBlock::Attachment {
                media_type: "application/pdf".to_owned(),
                filename: Some("doc.pdf".to_owned()),
                source: AttachmentSource::Base64 {
                    data: "cGRm".to_owned(),
                },
            },
            ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: Some("chart.png".to_owned()),
                source: AttachmentSource::Base64 {
                    data: "iVBORw0KGgo=".to_owned(),
                },
            },
        ]
    );

    harness.finish().await
}

#[tokio::test]
async fn resource_link_enforces_configured_attachment_max_bytes() -> Result<()> {
    let dir = TempDir::new()?;
    let png_path = dir.path().join("chart.png");
    std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n1234567890")?;

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([text_turn("unreachable")]));
    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_limit(4, move |cwd| {
        Ok(AcpSession::new(make_agent(
            Arc::clone(&wire),
            cwd.unwrap_or_else(|| default_cwd.clone()),
        )))
    });

    let session_id = harness.new_session(1).await?;
    let file_uri = format!("file://{}", png_path.display());
    harness
        .send_prompt(
            2,
            &session_id,
            json!([{ "type": "resource_link", "uri": file_uri }]),
        )
        .await?;
    let err_resp = harness.read().await?;
    assert_eq!(err_resp["id"], 2);
    assert_eq!(err_resp["error"]["code"], INVALID_PARAMS);

    harness.finish().await
}

#[tokio::test]
async fn prompt_agent_error_emits_internal_error() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([error_turn(
        ClientError::StreamParse("upstream boom".to_owned()),
    )]));
    let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;

    harness.send_prompt(2, &session_id, json!("fail")).await?;
    let err_resp = harness.read().await?;
    assert_eq!(err_resp["id"], 2);
    assert_eq!(err_resp["error"]["code"], INTERNAL_ERROR);

    harness.finish().await
}

#[tokio::test]
async fn session_cancel_cancels_in_flight_tool_execution() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let tool: Arc<dyn ox_core::tools::Tool> = Arc::new(BlockingTool {
        started: Mutex::new(Some(started_tx)),
        dropped: Mutex::new(Some(dropped_tx)),
    });

    let mut harness = TestHarness::spawn_with_factory(move |cwd| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::clone(&tool));
        Ok(AcpSession::new(
            AgentTestBuilder::new(cwd.unwrap_or_else(|| default_cwd.clone()))
                .turns([tool_call_turn("call_1", "block_forever", json!({}))])
                .tools(tools)
                .build(),
        ))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("run tool"))
        .await?;

    let tool_update = harness.read().await?;
    assert_eq!(
        tool_update["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    started_rx.await?;

    harness.send_cancel(3, &session_id).await?;

    let cancel_resp = harness.read().await?;
    assert_eq!(cancel_resp["id"], 3);

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 2);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx).await??;

    harness.finish().await
}

#[tokio::test]
async fn session_cancel_split_across_stream_events_preserves_partial_bytes() -> Result<()> {
    let dir = TempDir::new()?;
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
    let wire: Arc<dyn Wire> = Arc::new(ChannelWire {
        rx: Mutex::new(Some(event_rx)),
    });
    let (mut harness, mut bytes_read_rx) =
        TestHarness::spawn_with_wire_and_counter(wire, dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;
    harness.send_prompt(2, &session_id, json!("stream")).await?;

    event_tx
        .send(ResponseEvent::TextDelta("part1".to_owned()))
        .await?;
    let chunk1 = harness.read().await?;
    assert_eq!(chunk1["params"]["update"]["content"]["text"], "part1");

    let cancel_json = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        })
    );
    let split_at = cancel_json.len() / 2;
    let bytes_before = *bytes_read_rx.borrow();
    harness
        .send_raw(&cancel_json.as_bytes()[..split_at])
        .await?;
    bytes_read_rx
        .wait_for(|&total| total >= bytes_before + split_at)
        .await?;

    event_tx
        .send(ResponseEvent::TextDelta("part2".to_owned()))
        .await?;
    let chunk2 = harness.read().await?;
    assert_eq!(chunk2["params"]["update"]["content"]["text"], "part2");

    harness
        .send_raw(&cancel_json.as_bytes()[split_at..])
        .await?;

    let cancel_resp = harness.read().await?;
    assert_eq!(cancel_resp["id"], 3);
    assert_eq!(cancel_resp["result"], json!({}));

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 2);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    harness.finish().await
}

#[tokio::test]
async fn in_flight_prompt_rejects_invalid_version_other_session_cancel_and_concurrent_requests()
-> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;
    let other_session_id = harness.new_session(2).await?;

    harness.send_prompt(3, &session_id, json!("hang")).await?;

    harness
        .send(&json!({
            "jsonrpc": "1.0",
            "id": 4,
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        }))
        .await?;
    let version_err = harness.read().await?;
    assert_eq!(version_err["id"], 4);
    assert_eq!(version_err["error"]["code"], INVALID_REQUEST);

    harness.send_cancel(5, &other_session_id).await?;
    let wrong_session_err = harness.read().await?;
    assert_eq!(wrong_session_err["id"], 5);
    assert_eq!(wrong_session_err["error"]["code"], INVALID_REQUEST);

    harness.send_rpc(6, "session/new", Some(json!({}))).await?;
    let concurrent_err = harness.read().await?;
    assert_eq!(concurrent_err["id"], 6);
    assert_eq!(concurrent_err["error"]["code"], INVALID_REQUEST);

    harness.send_cancel(7, &session_id).await?;
    let cancel_resp = harness.read().await?;
    assert_eq!(cancel_resp["id"], 7);
    assert_eq!(cancel_resp["result"], json!({}));

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    harness.send_rpc(8, "shutdown", None).await?;
    let shutdown_resp = harness.read().await?;
    assert_eq!(shutdown_resp["id"], 8);

    harness.finish().await
}

#[tokio::test]
async fn stdin_eof_mid_prompt_cancels_and_ignores_in_flight_blank_lines() -> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;

    harness.send_prompt(2, &session_id, json!("hang")).await?;

    harness.send_raw(b"\n").await?;
    harness.close();

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 2);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    harness.finish().await
}

#[tokio::test]
async fn mid_prompt_shutdown_cancels_prompt_and_replies_to_both() -> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    let session_id = harness.new_session(1).await?;

    harness.send_prompt(2, &session_id, json!("hang")).await?;
    harness.send_rpc(3, "shutdown", None).await?;

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 2);
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    let shutdown_resp = harness.read().await?;
    assert_eq!(shutdown_resp["id"], 3);
    assert_eq!(shutdown_resp["result"], json!({}));

    harness.finish().await
}

#[tokio::test]
async fn suppresses_error_responses_for_invalid_notifications() -> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/prompt",
            "params": { "wrong": true },
        }))
        .await?;

    let session_id = harness.new_session(1).await?;
    assert_eq!(session_id, "session-1");

    harness.finish().await
}

#[tokio::test]
async fn handles_jsonrpc_and_agent_errors() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let mut calls = 0usize;
    let mut harness = TestHarness::spawn_with_factory(move |cwd| {
        calls += 1;
        if calls == 1 {
            Ok(AcpSession::new(make_agent(
                Arc::new(BlockingWire),
                cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        } else {
            Err(anyhow!("boom"))
        }
    });

    harness.send_raw(b"not json\n\n").await?;
    let parse_err = harness.read().await?;
    assert_eq!(parse_err["error"]["code"], PARSE_ERROR);

    harness
        .send(&json!({ "jsonrpc": "1.0", "id": 1, "method": "initialize" }))
        .await?;
    let ver_err = harness.read().await?;
    assert_eq!(ver_err["error"]["code"], INVALID_REQUEST);

    for (id, method, params, expected_code) in [
        (2, "unknown/method", None, METHOD_NOT_FOUND),
        (3, "session/new", Some(json!("bad")), INVALID_PARAMS),
        (4, "session/prompt", None, INVALID_PARAMS),
        (
            5,
            "session/prompt",
            Some(json!({ "wrong": true })),
            INVALID_PARAMS,
        ),
        (
            6,
            "session/prompt",
            Some(json!({ "sessionId": "missing", "prompt": "hi" })),
            INVALID_PARAMS,
        ),
        (
            7,
            "session/cancel",
            Some(json!({ "wrong": true })),
            INVALID_PARAMS,
        ),
        (
            8,
            "session/cancel",
            Some(json!({ "sessionId": "missing" })),
            INVALID_PARAMS,
        ),
    ] {
        harness.send_rpc(id, method, params).await?;
        let resp = harness.read().await?;
        assert_eq!(resp["id"], id, "id {id} ({method})");
        assert_eq!(resp["error"]["code"], expected_code, "id {id} ({method})");
    }

    let session_id = harness.new_session(9).await?;

    harness.send_cancel(10, &session_id).await?;
    let idle_cancel = harness.read().await?;
    assert_eq!(idle_cancel["result"], json!({}));

    harness.send_rpc(11, "session/new", None).await?;
    let internal_err = harness.read().await?;
    assert_eq!(internal_err["id"], 11);
    assert_eq!(internal_err["error"]["code"], INTERNAL_ERROR);

    harness.finish().await
}

struct TestHarness {
    client_tx: Option<DuplexStream>,
    client_rx: BufReader<DuplexStream>,
    server_task: JoinHandle<Result<()>>,
}

impl TestHarness {
    fn spawn_with_factory<F>(factory: F) -> Self
    where
        F: FnMut(Option<PathBuf>) -> Result<AcpSession> + Send + 'static,
    {
        Self::spawn_with_limit(AttachmentsConfig::default().max_bytes, factory)
    }

    fn spawn_with_limit<F>(attachment_max_bytes: usize, factory: F) -> Self
    where
        F: FnMut(Option<PathBuf>) -> Result<AcpSession> + Send + 'static,
    {
        let (client_tx, server_rx) = duplex(16 * 1024);
        let (server_tx, client_rx) = duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, attachment_max_bytes, factory).await
        });
        Self {
            client_tx: Some(client_tx),
            client_rx: BufReader::new(client_rx),
            server_task,
        }
    }

    fn spawn_with_wire(wire: Arc<dyn Wire>, default_cwd: PathBuf) -> Self {
        Self::spawn_with_factory(move |cwd| {
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire),
                cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        })
    }

    fn spawn_with_wire_and_counter(
        wire: Arc<dyn Wire>,
        default_cwd: PathBuf,
    ) -> (Self, watch::Receiver<usize>) {
        let (client_tx, server_rx) = duplex(16 * 1024);
        let (server_tx, client_rx) = duplex(16 * 1024);
        let (bytes_tx, bytes_rx) = watch::channel(0usize);
        let counting_rx = CountingReader {
            inner: server_rx,
            bytes_read: bytes_tx,
            total: 0,
        };
        let max_bytes = AttachmentsConfig::default().max_bytes;
        let server_task = tokio::spawn(async move {
            serve_stdio(counting_rx, server_tx, max_bytes, move |cwd| {
                Ok(AcpSession::new(make_agent(
                    Arc::clone(&wire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                )))
            })
            .await
        });
        (
            Self {
                client_tx: Some(client_tx),
                client_rx: BufReader::new(client_rx),
                server_task,
            },
            bytes_rx,
        )
    }

    async fn send(&mut self, value: &Value) -> Result<()> {
        let tx = self
            .client_tx
            .as_mut()
            .ok_or_else(|| anyhow!("client_tx already closed"))?;
        ox_jsonrpc::write_message(tx, value).await?;
        Ok(())
    }

    async fn send_rpc(&mut self, id: u64, method: &str, params: Option<Value>) -> Result<()> {
        let mut req = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            req["params"] = params;
        }
        self.send(&req).await
    }

    async fn new_session(&mut self, id: u64) -> Result<String> {
        self.send_rpc(id, "session/new", None).await?;
        let resp = self.read().await?;
        assert_eq!(resp["id"], id);
        Ok(resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned())
    }

    async fn send_prompt(&mut self, id: u64, session_id: &str, prompt: Value) -> Result<()> {
        self.send_rpc(
            id,
            "session/prompt",
            Some(json!({ "sessionId": session_id, "prompt": prompt })),
        )
        .await
    }

    async fn send_cancel(&mut self, id: u64, session_id: &str) -> Result<()> {
        self.send_rpc(
            id,
            "session/cancel",
            Some(json!({ "sessionId": session_id })),
        )
        .await
    }

    async fn send_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let tx = self
            .client_tx
            .as_mut()
            .ok_or_else(|| anyhow!("client_tx already closed"))?;
        tx.write_all(bytes).await?;
        tx.flush().await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let line = ox_jsonrpc::read_line(&mut self.client_rx)
            .await?
            .ok_or_else(|| anyhow!("unexpected EOF from server"))?;
        Ok(serde_json::from_str(&line)?)
    }

    fn close(&mut self) {
        self.client_tx.take();
    }

    async fn finish(mut self) -> Result<()> {
        self.close();
        self.server_task.await?
    }
}

struct CountingReader {
    inner: DuplexStream,
    bytes_read: watch::Sender<usize>,
    total: usize,
}

impl AsyncRead for CountingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let delta = buf.filled().len().saturating_sub(before);
            if delta > 0 {
                self.total += delta;
                self.bytes_read.send_replace(self.total);
            }
        }
        poll
    }
}

fn make_agent(wire: Arc<dyn Wire>, cwd: PathBuf) -> Agent {
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubReadTool));
    AgentTestBuilder::new(cwd).wire(wire).tools(tools).build()
}

struct StubReadTool;

#[async_trait]
impl ox_core::tools::Tool for StubReadTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "read".into(),
            description: "Reads a file relative to cwd.".into(),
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

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ox_core::tools::ToolError::InvalidArgs("missing path".into()))?;
        let content = std::fs::read_to_string(ctx.resolve_path(path))?;
        Ok(ox_core::tools::ToolOutput::ok(content))
    }
}

struct ChannelWire {
    rx: Mutex<Option<tokio::sync::mpsc::Receiver<ResponseEvent>>>,
}

#[async_trait]
impl Wire for ChannelWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        let rx = self
            .rx
            .lock()
            .expect("lock rx")
            .take()
            .expect("single turn");
        let stream = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|ev| (Ok(ev), rx))
        });
        Ok(Box::pin(stream))
    }
}

struct BlockingWire;

#[async_trait]
impl Wire for BlockingWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        let pending = stream::pending();
        Ok(Box::pin(pending))
    }
}

struct BlockingTool {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait]
impl ox_core::tools::Tool for BlockingTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "block_forever".into(),
            description: "Blocks until cancelled.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        if let Some(tx) = self.started.lock().expect("lock started").take() {
            _ = tx.send(());
        }
        let _guard = DropNotifier(self.dropped.lock().expect("lock dropped").take());
        std::future::pending::<()>().await;
        Ok(ox_core::tools::ToolOutput::ok("unreachable"))
    }
}

struct DropNotifier(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for DropNotifier {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            _ = tx.send(());
        }
    }
}
