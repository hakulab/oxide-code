//! End-to-end duplex-stream tests for the `ox-acp` JSON-RPC 2.0 stdio server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::stream;
use indoc::indoc;
use insta::assert_json_snapshot;
use ox_acp::{AcpServerConfig, AcpSession, AcpSessionRequest, serve_stdio};
use ox_core::agent::{Agent, AgentConfig};
use ox_core::catalog::{ModelCatalog, ModelPricing};
use ox_core::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire,
};
use ox_core::config::{
    AttachmentsConfig, CompactionConfig, ModelConfig, ProviderConfig, ProviderWire,
};
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginCommand, PluginCommandArg, PluginLifecycleEvent, PluginManager, PluginManifest,
};
use ox_core::session::{SessionArchiveFilter, SessionStore};
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT,
    error_turn, events_turn, text_turn, tool_call_turn,
};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolContext, ToolRegistry};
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
    assert_eq!(init["result"]["agentInfo"]["name"], "ox");
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], false);
    assert_eq!(init["result"]["authMethods"], json!([]));

    let session_id = harness.new_session(2).await?;
    assert_session_id(&session_id);

    harness
        .send_prompt(
            3,
            &session_id,
            json!([{ "type": "text", "text": "say hi" }]),
        )
        .await?;
    let turn_frames: Vec<Value> = vec![
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
        harness.read().await?,
    ]
    .into_iter()
    .map(|frame| redact_session_id(frame, &session_id))
    .collect();
    assert_json_snapshot!(turn_frames, @r#"
    [
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "<session-id>",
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
          "sessionId": "<session-id>",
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
          "sessionId": "<session-id>",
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

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        seen_dirs_clone
            .lock()
            .expect("lock dirs")
            .push(req.cwd.clone());
        Ok(AcpSession::new(make_agent(
            Arc::clone(&wire_clone),
            req.cwd.unwrap_or_else(|| default_cwd.clone()),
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
    let session_1 = null_session["result"]["sessionId"]
        .as_str()
        .expect("session_1")
        .to_owned();
    assert_session_id(&session_1);
    _ = harness.expect_available_commands_update(&session_1).await?;

    harness
        .send_rpc(2, "session/new", Some(json!({ "cwd": session_cwd })))
        .await?;
    let cwd_session = harness.read().await?;
    let session_2 = cwd_session["result"]["sessionId"]
        .as_str()
        .expect("session_2")
        .to_owned();
    assert_session_id(&session_2);
    assert_ne!(session_1, session_2);
    _ = harness.expect_available_commands_update(&session_2).await?;

    harness.send_prompt(3, &session_2, json!("turn 1")).await?;
    _ = harness.read().await?;
    let first_done = harness.read().await?;
    assert_eq!(first_done["result"]["stopReason"], "end_turn");

    harness.send_prompt(4, &session_2, json!("turn 2")).await?;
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

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let resolved = req.cwd.unwrap_or_else(|| default_cwd.clone());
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
    _ = harness.expect_available_commands_update(&session_a).await?;

    harness
        .send_rpc(2, "session/new", Some(json!({ "cwd": dir_b.path() })))
        .await?;
    let session_b = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("session_b")
        .to_owned();
    _ = harness.expect_available_commands_update(&session_b).await?;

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

    let workdir_str = dir.path().display().to_string();
    let mut frames = Vec::with_capacity(4);
    for _ in 0..4 {
        frames.push(redact_workdir(
            redact_session_id(harness.read().await?, &session_id),
            &workdir_str,
        ));
    }
    assert_json_snapshot!(frames, @r#"
    [
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "<session-id>",
          "update": {
            "kind": "read",
            "locations": [
              {
                "path": "<workdir>/note.txt"
              }
            ],
            "name": "read",
            "rawInput": {
              "path": "note.txt"
            },
            "sessionUpdate": "tool_call",
            "status": "in_progress",
            "title": "read: note.txt",
            "toolCallId": "call_1"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "<session-id>",
          "update": {
            "content": [
              {
                "content": {
                  "text": "hello from disk\n",
                  "type": "text"
                },
                "type": "content"
              }
            ],
            "locations": [
              {
                "path": "<workdir>/note.txt"
              }
            ],
            "rawOutput": "hello from disk\n",
            "sessionUpdate": "tool_call_update",
            "status": "completed",
            "title": "read: note.txt",
            "toolCallId": "call_1"
          }
        }
      },
      {
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
          "sessionId": "<session-id>",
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

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubReadTool));
        Ok(AcpSession::new(
            AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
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
        init["result"]["agentCapabilities"]["promptCapabilities"],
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
    let mut harness = TestHarness::spawn_with_limit(4, move |req| {
        Ok(AcpSession::new(make_agent(
            Arc::clone(&wire),
            req.cwd.unwrap_or_else(|| default_cwd.clone()),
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

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::clone(&tool));
        Ok(AcpSession::new(
            AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
                .turns([tool_call_turn("call_1", "block_forever", json!({}))])
                .tools(tools)
                .session_mode(ox_core::permissions::SessionMode::Yolo)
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
async fn in_flight_prompt_rejects_invalid_version_while_allowing_other_session_requests()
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
    let other_cancel_ok = harness.read().await?;
    assert_eq!(other_cancel_ok["id"], 5);
    assert_eq!(other_cancel_ok["result"], json!({}));

    harness.send_rpc(6, "session/new", Some(json!({}))).await?;
    let new_session_ok = harness.read().await?;
    assert_eq!(new_session_ok["id"], 6);
    let other_session_id = new_session_ok["result"]["sessionId"]
        .as_str()
        .expect("sessionId");
    _ = harness
        .expect_available_commands_update(other_session_id)
        .await?;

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
    assert_session_id(&session_id);

    harness.finish().await
}

#[tokio::test]
async fn handles_jsonrpc_and_agent_errors() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();
    let mut calls = 0usize;
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        calls += 1;
        if calls == 1 {
            Ok(AcpSession::new(make_agent(
                Arc::new(BlockingWire),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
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

#[tokio::test]
async fn bidirectional_permission_allow_reject_and_cancel_while_awaiting() -> Result<()> {
    let dir = TempDir::new()?;
    std::fs::write(dir.path().join("note.txt"), "approved content\n")?;
    let default_cwd = dir.path().to_path_buf();

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_allow", "read", json!({ "path": "note.txt" })),
        text_turn("allowed"),
        tool_call_turn("call_reject", "read", json!({ "path": "note.txt" })),
        text_turn("rejected"),
        tool_call_turn("call_cancel", "read", json!({ "path": "note.txt" })),
        text_turn("unreachable"),
    ]));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let agent = make_agent(
            Arc::clone(&wire),
            req.cwd.unwrap_or_else(|| default_cwd.clone()),
        )
        .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("read with allow"))
        .await?;
    let start = harness.read().await?;
    assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");

    let perm_req = harness.read().await?;
    assert_eq!(perm_req["method"], "session/request_permission");
    assert_eq!(perm_req["id"], "ox-perm-1");
    assert_eq!(perm_req["params"]["sessionId"], session_id);
    assert_eq!(perm_req["params"]["toolCall"]["toolCallId"], "call_allow");
    assert_eq!(perm_req["params"]["toolCall"]["kind"], "read");
    assert_eq!(perm_req["params"]["toolCall"]["title"], "read: note.txt");
    assert_eq!(
        perm_req["params"]["toolCall"]["locations"],
        json!([{ "path": dir.path().join("note.txt").display().to_string() }])
    );
    assert_eq!(
        permission_option_ids(&perm_req),
        ["allow_once", "allow_always", "reject_once", "reject_always"]
    );

    harness
        .send_permission_outcome("ox-perm-1", "allow_once")
        .await?;

    let tool_done = harness.read().await?;
    assert_eq!(
        tool_done["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(tool_done["params"]["update"]["status"], "completed");
    assert_eq!(
        tool_done["params"]["update"]["rawOutput"],
        "approved content\n"
    );
    let text_chunk = harness.read().await?;
    assert_eq!(text_chunk["params"]["update"]["content"]["text"], "allowed");
    let prompt_done = harness.read().await?;
    assert_eq!(prompt_done["id"], 2);
    assert_eq!(prompt_done["result"]["stopReason"], "end_turn");

    harness
        .send_prompt(3, &session_id, json!("read with reject"))
        .await?;
    _ = harness.read().await?;
    let perm_req_2 = harness.read().await?;
    assert_eq!(perm_req_2["method"], "session/request_permission");
    assert_eq!(perm_req_2["id"], "ox-perm-2");

    harness
        .send_permission_outcome("ox-perm-2", "reject_once")
        .await?;

    let tool_failed = harness.read().await?;
    assert_eq!(tool_failed["params"]["update"]["status"], "failed");
    assert!(
        tool_failed["params"]["update"]["rawOutput"]
            .as_str()
            .expect("rawOutput")
            .contains("Permission denied")
    );
    _ = harness.read().await?;
    let prompt_done_2 = harness.read().await?;
    assert_eq!(prompt_done_2["id"], 3);
    assert_eq!(prompt_done_2["result"]["stopReason"], "end_turn");

    harness
        .send_prompt(4, &session_id, json!("read then cancel"))
        .await?;
    _ = harness.read().await?;
    let perm_req_3 = harness.read().await?;
    assert_eq!(perm_req_3["method"], "session/request_permission");
    assert_eq!(perm_req_3["id"], "ox-perm-3");

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id }
        }))
        .await?;

    let prompt_done_3 = harness.read().await?;
    assert_eq!(prompt_done_3["id"], 4);
    assert_eq!(prompt_done_3["result"]["stopReason"], "cancelled");

    harness.finish().await
}

#[tokio::test]
async fn cancel_request_notifications_work_idle_and_in_flight() -> Result<()> {
    let dir = TempDir::new()?;
    let mut harness =
        TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 999 }
        }))
        .await?;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": 999 }
        }))
        .await?;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": "nonexistent" }
        }))
        .await?;

    let session_id = harness.new_session(1).await?;

    harness.send_prompt(2, &session_id, json!("hang 1")).await?;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 2 }
        }))
        .await?;
    let resp_1 = harness.read().await?;
    assert_eq!(resp_1["id"], 2);
    assert_eq!(resp_1["result"]["stopReason"], "cancelled");

    harness.send_prompt(3, &session_id, json!("hang 2")).await?;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": 3 }
        }))
        .await?;
    let resp_2 = harness.read().await?;
    assert_eq!(resp_2["id"], 3);
    assert_eq!(resp_2["result"]["stopReason"], "cancelled");

    harness.finish().await
}

#[tokio::test]
async fn cancel_drains_session_end_hook_and_closed_stdout_exits_cleanly() -> Result<()> {
    let dir = TempDir::new()?;
    let marker = dir.path().join("session_end.marker");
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

    let session_id = harness.new_session(1).await?;
    harness.send_prompt(2, &session_id, json!("hang")).await?;
    wire_entered.notified().await;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id }
        }))
        .await?;

    let resp = harness.read().await?;
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["stopReason"], "cancelled");
    assert_eq!(
        std::fs::read_to_string(&marker)?,
        "ended\n",
        "SessionEnd hook should finish during cancel drain before prompt response"
    );

    let (mut client_tx, server_rx) = duplex(16 * 1024);
    let (server_tx, client_rx) = duplex(16 * 1024);
    let cwd = dir.path().to_path_buf();
    let server_task = tokio::spawn(async move {
        serve_stdio(
            server_rx,
            server_tx,
            AcpServerConfig::new(AttachmentsConfig::default().max_bytes),
            move |_| {
                let cwd = cwd.clone();
                async move {
                    Ok(AcpSession::new(make_agent(
                        Arc::new(ScriptedWire::from_turns([text_turn("ignored")])),
                        cwd,
                    )))
                }
            },
        )
        .await
    });
    drop(client_rx);
    ox_jsonrpc::write_message(
        &mut client_tx,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
    )
    .await?;
    drop(client_tx);
    server_task.await??;

    harness.finish().await
}

#[tokio::test]
async fn stray_response_frames_outside_prompt_are_ignored_without_parse_error() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "ox-perm-1",
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } },
        }))
        .await?;
    harness
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "ox-perm-2",
            "error": { "code": -32800, "message": "cancelled" },
        }))
        .await?;

    harness.send_rpc(1, "initialize", None).await?;
    let init = harness.read().await?;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], 1);

    harness.send_rpc(2, "shutdown", None).await?;
    let shutdown = harness.read().await?;
    assert_eq!(shutdown["id"], 2);
    assert_eq!(shutdown["result"], json!({}));

    harness.finish().await
}

#[tokio::test]
async fn compaction_updates_adapt_to_client_capabilities() -> Result<()> {
    let fallback_updates = run_compaction_case(false).await?;
    assert!(
        fallback_updates.iter().any(|u| {
            u["sessionUpdate"] == "agent_thought_chunk"
                && u["content"]["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("[compaction]"))
        }),
        "expected fallback [compaction] thought chunk: {fallback_updates:?}"
    );
    assert!(
        !fallback_updates.iter().any(|u| {
            u["sessionUpdate"] == "compaction_update" || u["sessionUpdate"] == "notice"
        }),
        "must not emit structured compaction updates without client capability: {fallback_updates:?}"
    );

    let structured_updates = run_compaction_case(true).await?;
    assert!(
        structured_updates
            .iter()
            .any(|u| { u["sessionUpdate"] == "compaction_update" && u["status"] == "in_progress" }),
        "expected structured compaction in_progress: {structured_updates:?}"
    );
    assert!(
        structured_updates
            .iter()
            .any(|u| u["sessionUpdate"] == "compaction_update" && u["status"] == "completed"),
        "expected structured compaction completed: {structured_updates:?}"
    );
    assert!(
        structured_updates
            .iter()
            .any(|u| u["sessionUpdate"] == "notice" && u["level"] == "warning"),
        "expected structured notice warning: {structured_updates:?}"
    );

    Ok(())
}

async fn run_compaction_case(advertise_caps: bool) -> Result<Vec<Value>> {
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
                ScriptedReply::Result(json!({ "summary": "summary of turn 1" }))
            })
            .connect()
            .await
            .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![compactor]));
    let wire = compaction_wire();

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
            Arc::clone(&wire),
            Arc::new(tools),
            ToolContext::new(req.cwd.unwrap_or_else(|| default_cwd.clone())),
            config,
        )
        .with_plugins(Arc::clone(&plugins));
        Ok(AcpSession::new(agent))
    });

    let init_params = if advertise_caps {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": { "session": { "compaction": true, "notices": true } }
        })
    } else {
        json!({ "protocolVersion": 1 })
    };
    harness.send_rpc(1, "initialize", Some(init_params)).await?;
    _ = harness.read().await?;

    let session_id = harness.new_session(2).await?;
    harness
        .send_prompt(3, &session_id, json!("setup history"))
        .await?;
    while harness.read().await?.get("id") != Some(&json!(3)) {}

    harness
        .send_prompt(4, &session_id, json!("trigger compact"))
        .await?;
    let mut updates = Vec::new();
    loop {
        let msg = harness.read().await?;
        if msg.get("id") == Some(&json!(4)) {
            break;
        }
        if let Some(update) = msg.pointer("/params/update") {
            updates.push(update.clone());
        }
    }
    harness.finish().await?;
    Ok(updates)
}

fn compaction_wire() -> Arc<dyn Wire> {
    Arc::new(ScriptedWire::from_turns([
        text_turn("history reply"),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 900,
                output_tokens: 100,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::ToolCall {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "note.txt" }),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 950,
                output_tokens: 50,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::TextDelta("turn2".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]),
    ]))
}

fn assert_session_id(value: &str) {
    let parts: Vec<&str> = value.split('-').collect();
    assert_eq!(
        parts.len(),
        3,
        "expected generate_session_id() 3-segment format, got `{value}`"
    );
    assert!(
        parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_hexdigit())),
        "expected non-empty hex segments in session id, got `{value}`"
    );
}

struct NotifyingBlockingWire(Arc<tokio::sync::Notify>);

#[async_trait]
impl Wire for NotifyingBlockingWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        self.0.notify_one();
        let pending = stream::pending();
        Ok(Box::pin(pending))
    }
}

fn permission_option_ids(perm_req: &Value) -> Vec<&str> {
    perm_req["params"]["options"]
        .as_array()
        .expect("options array")
        .iter()
        .filter_map(|opt| opt["optionId"].as_str())
        .collect()
}

fn redact_session_id(mut value: Value, session_id: &str) -> Value {
    if let Some(sid) = value.pointer_mut("/params/sessionId")
        && sid.as_str() == Some(session_id)
    {
        *sid = Value::String("<session-id>".to_owned());
    }
    value
}

fn redact_workdir(mut value: Value, workdir: &str) -> Value {
    if let Some(locations) = value
        .pointer_mut("/params/update/locations")
        .and_then(Value::as_array_mut)
    {
        for loc in locations {
            if let Some(path) = loc.get_mut("path")
                && let Some(raw) = path.as_str()
                && let Some(rest) = raw.strip_prefix(workdir)
            {
                *path = Value::String(format!("<workdir>{rest}"));
            }
        }
    }
    value
}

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

    let mut harness = TestHarness::spawn_with_config(
        AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
            .with_session_store(Arc::clone(&store)),
        move |req| {
            seen_dirs_clone
                .lock()
                .expect("lock dirs")
                .push(req.cwd.clone());
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire_dyn),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        },
    );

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

    // Persisted history matches TUI Esc: completed turn + submitted prompt, no partial assistant chunk.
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

    // Verify 60-character truncation with `...` matches CLI/TUI title derivation.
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
async fn session_new_and_load_advertise_modes_and_config_options_with_and_without_classifier()
-> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let wire_plain = Arc::new(ScriptedWire::from_turns([]));
    let wire_plain_dyn: Arc<dyn Wire> = wire_plain.clone();
    let cwd = dir.path().to_path_buf();
    let plain_cfg = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));
    let mut plain_harness = TestHarness::spawn_with_config(plain_cfg, move |req| {
        let resolver = make_test_model_resolver(Arc::clone(&wire_plain_dyn));
        let agent = make_agent(
            Arc::clone(&wire_plain_dyn),
            req.cwd.unwrap_or_else(|| cwd.clone()),
        );
        Ok(AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary"))
    });

    plain_harness
        .send_rpc(1, "session/new", Some(json!({})))
        .await?;
    let created = plain_harness.read().await?;
    assert_eq!(created["id"], 1);
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    assert_eq!(created["result"]["modes"]["currentModeId"], "manual");
    let plain_mode_ids: Vec<&str> = created["result"]["modes"]["availableModes"]
        .as_array()
        .expect("availableModes")
        .iter()
        .map(|mode| mode["id"].as_str().expect("mode id"))
        .collect();
    assert_eq!(plain_mode_ids, vec!["manual", "plan", "yolo"]);

    let config_options = created["result"]["configOptions"]
        .as_array()
        .expect("configOptions");
    assert_eq!(config_options.len(), 3);
    assert_eq!(config_options[0]["id"], "mode");
    assert_eq!(config_options[0]["category"], "mode");
    assert_eq!(config_options[0]["currentValue"], "manual");
    assert_eq!(config_options[1]["id"], "model");
    assert_eq!(config_options[1]["category"], "model");
    assert_eq!(config_options[1]["currentValue"], "primary");
    assert_eq!(config_options[2]["id"], "thought_level");
    assert_eq!(config_options[2]["category"], "thought_level");
    assert_eq!(config_options[2]["currentValue"], "default");
    plain_harness.finish().await?;

    let wire_classifier = Arc::new(ScriptedWire::from_turns([]));
    let wire_classifier_dyn: Arc<dyn Wire> = wire_classifier.clone();
    let cwd2 = dir.path().to_path_buf();
    let classifier_cfg = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));
    let mut classifier_harness = TestHarness::spawn_with_config(classifier_cfg, move |req| {
        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: Vec::new(),
            command: vec!["true".to_owned()],
            timeout_ms: Some(1_000),
            on_error: HookErrorPolicy::default(),
        }]);
        let resolver = make_test_model_resolver(Arc::clone(&wire_classifier_dyn));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd2.clone()))
            .wire(Arc::clone(&wire_classifier_dyn))
            .session_mode(SessionMode::Auto)
            .build()
            .with_hooks(hooks);
        Ok(AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary"))
    });

    classifier_harness
        .send_rpc(2, "session/load", Some(json!({ "sessionId": session_id })))
        .await?;
    let loaded = classifier_harness.read().await?;
    assert_eq!(loaded["id"], 2);
    assert_eq!(loaded["result"]["modes"]["currentModeId"], "auto");
    let classifier_mode_ids: Vec<&str> = loaded["result"]["modes"]["availableModes"]
        .as_array()
        .expect("availableModes")
        .iter()
        .map(|mode| mode["id"].as_str().expect("mode id"))
        .collect();
    assert_eq!(classifier_mode_ids, vec!["auto", "plan", "manual", "yolo"]);
    assert_eq!(loaded["result"]["configOptions"][0]["currentValue"], "auto");

    classifier_harness.finish().await
}

#[tokio::test]
async fn session_set_mode_switches_mode_emits_updates_and_rejects_auto_without_classifier()
-> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call-1", "write_stub", json!({})),
        text_turn("done"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubWriteTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire_dyn))
            .tools(tools)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_rpc(
            2,
            "session/set_mode",
            Some(json!({ "sessionId": session_id, "modeId": "auto" })),
        )
        .await?;
    let auto_err = harness.read().await?;
    assert_eq!(auto_err["id"], 2);
    assert_eq!(auto_err["error"]["code"], INVALID_PARAMS);

    harness
        .send_rpc(
            3,
            "session/set_mode",
            Some(json!({ "sessionId": session_id, "modeId": "yolo" })),
        )
        .await?;
    let mode_update = harness.read().await?;
    assert_eq!(
        mode_update["params"]["update"],
        json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": "yolo",
        })
    );
    let config_update = harness.read().await?;
    assert_eq!(
        config_update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        config_update["params"]["update"]["configOptions"][0]["currentValue"],
        "yolo"
    );
    let resp = harness.read().await?;
    assert_eq!(resp["id"], 3);
    assert_eq!(resp["result"], json!({}));

    // In YOLO mode, write_stub executes without a session/request_permission roundtrip.
    harness.send_prompt(4, &session_id, json!("write")).await?;
    let tool_start = harness.read().await?;
    assert_eq!(tool_start["params"]["update"]["sessionUpdate"], "tool_call");
    let tool_done = harness.read().await?;
    assert_eq!(
        tool_done["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(tool_done["params"]["update"]["status"], "completed");
    let msg = harness.read().await?;
    assert_eq!(
        msg["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let done = harness.read().await?;
    assert_eq!(done["id"], 4);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    harness.finish().await
}

#[tokio::test]
async fn session_set_config_option_updates_mode_model_and_thought_level_with_validation()
-> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first"),
        text_turn("second"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let resolver = make_test_model_resolver(Arc::clone(&wire_dyn));
        let agent = make_agent(
            Arc::clone(&wire_dyn),
            req.cwd.unwrap_or_else(|| cwd.clone()),
        );
        Ok(AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary"))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_set_config_option(2, &session_id, "mode", "plan")
        .await?;
    let mode_update = harness.read().await?;
    assert_eq!(
        mode_update["params"]["update"],
        json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" })
    );
    let config_update = harness.read().await?;
    assert_eq!(
        config_update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let mode_resp = harness.read().await?;
    assert_eq!(mode_resp["id"], 2);
    assert_eq!(
        mode_resp["result"]["configOptions"][0]["currentValue"],
        "plan"
    );

    harness
        .send_set_config_option(3, &session_id, "thought_level", "high")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let effort_resp = harness.read().await?;
    assert_eq!(effort_resp["id"], 3);
    assert_eq!(
        effort_resp["result"]["configOptions"][2]["currentValue"],
        "high"
    );

    harness.send_prompt(4, &session_id, json!("turn 1")).await?;
    _ = harness.read().await?;
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    harness
        .send_set_config_option(5, &session_id, "model", "plain")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let switched_resp = harness.read().await?;
    assert_eq!(switched_resp["id"], 5);
    let updated_options = switched_resp["result"]["configOptions"]
        .as_array()
        .expect("configOptions");
    assert_eq!(updated_options.len(), 2);
    assert_eq!(updated_options[1]["currentValue"], "plain");

    harness.send_prompt(6, &session_id, json!("turn 2")).await?;
    _ = harness.read().await?;
    assert_eq!(harness.read().await?["result"]["stopReason"], "end_turn");

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].model, TEST_MODEL);
    assert_eq!(recorded[0].reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(recorded[1].model, TEST_MODEL_ALT);
    assert_eq!(recorded[1].reasoning_effort, None);

    harness
        .send_set_config_option(7, &session_id, "unknown", "x")
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_set_config_option(8, "missing-session", "mode", "manual")
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness.finish().await
}

#[tokio::test]
async fn exit_plan_mode_approved_emits_mode_updates_and_enables_mutating_tools() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "exit-allow",
            EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Proceed with edits" }),
        ),
        tool_call_turn("write-1", "write_stub", json!({})),
        text_turn("implemented"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubWriteTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire_dyn))
            .tools(tools)
            .session_mode(SessionMode::Plan)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("execute plan"))
        .await?;
    let start = harness.read().await?;
    assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(start["params"]["update"]["kind"], "switch_mode");

    let perm = harness.read().await?;
    assert_eq!(perm["method"], "session/request_permission");
    let perm_id = perm["id"].as_str().expect("perm id").to_owned();
    harness
        .send_permission_outcome(&perm_id, "allow_once")
        .await?;

    let mode_update = harness.read().await?;
    assert_eq!(
        mode_update["params"]["update"],
        json!({ "sessionUpdate": "current_mode_update", "currentModeId": "manual" })
    );
    let cfg_update = harness.read().await?;
    assert_eq!(
        cfg_update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        cfg_update["params"]["update"]["configOptions"][0]["currentValue"],
        "manual"
    );
    let exit_result = harness.read().await?;
    assert_eq!(exit_result["params"]["update"]["status"], "completed");

    let write_start = harness.read().await?;
    assert_eq!(write_start["params"]["update"]["name"], "write_stub");
    let write_perm = harness.read().await?;
    assert_eq!(write_perm["method"], "session/request_permission");
    let write_perm_id = write_perm["id"].as_str().expect("write perm id").to_owned();
    harness
        .send_permission_outcome(&write_perm_id, "allow_once")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "implemented"
    );
    let done = harness.read().await?;
    assert_eq!(done["id"], 2);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    harness.finish().await
}

#[tokio::test]
async fn exit_plan_mode_rejected_keeps_plan_mode_without_mode_update() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "exit-deny",
            EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Ready to implement" }),
        ),
        text_turn("staying in plan"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubWriteTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire_dyn))
            .tools(tools)
            .session_mode(SessionMode::Plan)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("propose plan"))
        .await?;
    let start = harness.read().await?;
    assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(start["params"]["update"]["kind"], "switch_mode");

    let perm = harness.read().await?;
    assert_eq!(perm["method"], "session/request_permission");
    assert_eq!(perm["params"]["toolCall"]["kind"], "switch_mode");
    assert_eq!(perm["params"]["options"][0]["optionId"], "allow_once");
    assert_eq!(perm["params"]["options"][0]["name"], "Exit plan mode");
    let perm_id = perm["id"].as_str().expect("perm id").to_owned();
    harness
        .send_permission_outcome(&perm_id, "reject_once")
        .await?;

    let result = harness.read().await?;
    assert_eq!(
        result["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(result["params"]["update"]["status"], "failed");
    let msg = harness.read().await?;
    assert_eq!(
        msg["params"]["update"]["content"]["text"],
        "staying in plan"
    );
    let done = harness.read().await?;
    assert_eq!(done["id"], 2);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    harness.finish().await
}

#[tokio::test]
async fn session_set_mode_and_config_option_work_while_prompt_is_in_flight() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("write-1", "write_stub", json!({})),
        tool_call_turn("write-2", "write_stub", json!({})),
        text_turn("finished"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubWriteTool));
        let resolver = make_test_model_resolver(Arc::clone(&wire_dyn));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire_dyn))
            .tools(tools)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary"))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("run two writes"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    let perm = harness.read().await?;
    assert_eq!(perm["method"], "session/request_permission");
    let perm_id = perm["id"].as_str().expect("perm id").to_owned();

    harness
        .send_rpc(
            3,
            "session/set_mode",
            Some(json!({ "sessionId": session_id, "modeId": "yolo" })),
        )
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"],
        json!({ "sessionUpdate": "current_mode_update", "currentModeId": "yolo" })
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let set_mode_resp = harness.read().await?;
    assert_eq!(set_mode_resp["id"], 3);
    assert_eq!(set_mode_resp["result"], json!({}));

    harness
        .send_set_config_option(4, &session_id, "thought_level", "medium")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let set_cfg_resp = harness.read().await?;
    assert_eq!(set_cfg_resp["id"], 4);
    assert_eq!(
        set_cfg_resp["result"]["configOptions"][2]["currentValue"],
        "medium"
    );

    harness
        .send_permission_outcome(&perm_id, "allow_once")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "finished"
    );
    let done = harness.read().await?;
    assert_eq!(done["id"], 2);
    assert_eq!(done["result"]["stopReason"], "end_turn");

    harness.finish().await
}

#[tokio::test]
async fn permission_session_cache_caches_allow_always_and_reject_always_per_session() -> Result<()>
{
    let dir = TempDir::new()?;
    std::fs::write(dir.path().join("note.txt"), "cached content\n")?;
    let default_cwd = dir.path().to_path_buf();

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "note.txt" })),
        tool_call_turn("call_2", "read", json!({ "path": "note.txt" })),
        text_turn("allowed twice"),
        tool_call_turn("call_3", "bash", json!({ "command": "cargo test --lib" })),
        tool_call_turn("call_4", "bash", json!({ "command": "cargo test --doc" })),
        text_turn("denied twice"),
    ]));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubReadTool));
        tools.register(Arc::new(StubBashTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(Arc::clone(&wire))
            .tools(tools)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_prompt(2, &session_id, json!("read twice"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    let perm_req = harness.read().await?;
    assert_eq!(perm_req["method"], "session/request_permission");
    assert_eq!(
        perm_req["params"]["options"].as_array().map(Vec::len),
        Some(4)
    );
    harness
        .send_permission_outcome(perm_req["id"].as_str().expect("id"), "allow_always")
        .await?;

    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["toolCallId"],
        "call_2"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "allowed twice"
    );
    assert_eq!(harness.read().await?["id"], 2);

    harness
        .send_prompt(3, &session_id, json!("bash twice"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["toolCallId"],
        "call_3"
    );
    let bash_perm = harness.read().await?;
    assert_eq!(bash_perm["method"], "session/request_permission");
    assert_eq!(
        bash_perm["params"]["options"].as_array().map(Vec::len),
        Some(4)
    );
    harness
        .send_permission_outcome(bash_perm["id"].as_str().expect("id"), "reject_always")
        .await?;

    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "failed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["toolCallId"],
        "call_4"
    );
    let second_fail = harness.read().await?;
    assert_eq!(second_fail["params"]["update"]["status"], "failed");
    assert!(
        second_fail["params"]["update"]["rawOutput"]
            .as_str()
            .expect("rawOutput")
            .contains("Permission denied")
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "denied twice"
    );
    assert_eq!(harness.read().await?["id"], 3);

    harness.finish().await
}

#[tokio::test]
async fn uncacheable_bash_command_emits_two_permission_options_without_caching() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_sh", "bash", json!({ "command": "sh -c 'echo hi'" })),
        text_turn("done"),
    ]));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubBashTool));
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(Arc::clone(&wire))
            .tools(tools)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    harness.send_prompt(2, &session_id, json!("run sh")).await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    let perm_req = harness.read().await?;
    assert_eq!(perm_req["method"], "session/request_permission");
    assert_eq!(
        perm_req["params"]["options"],
        json!([
            { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" },
        ])
    );

    harness
        .send_permission_outcome(perm_req["id"].as_str().expect("id"), "allow_once")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["status"],
        "completed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "done"
    );
    assert_eq!(harness.read().await?["id"], 2);

    harness.finish().await
}

#[tokio::test]
async fn turn_usage_emits_usage_update_and_prompt_response_usage() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([events_turn([
        ResponseEvent::TextDelta("hello".to_owned()),
        ResponseEvent::Usage(Usage {
            input_tokens: 1_000,
            output_tokens: 200,
            reasoning_tokens: 40,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::EndTurn),
    ])]));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.context_window = Some(200_000);
        cfg.pricing = Some(ModelPricing {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        });
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(Arc::clone(&wire))
            .config(cfg)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    harness.send_prompt(2, &session_id, json!("hi")).await?;

    let text = harness.read().await?;
    assert_eq!(
        text["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );

    let usage_update = harness.read().await?;
    assert_eq!(
        usage_update["params"]["update"]["sessionUpdate"],
        "usage_update"
    );
    assert_eq!(usage_update["params"]["update"]["used"], 1_700);
    assert_eq!(usage_update["params"]["update"]["size"], 200_000);
    assert_eq!(usage_update["params"]["update"]["cost"]["currency"], "USD");

    let prompt_resp = harness.read().await?;
    assert_eq!(prompt_resp["id"], 2);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(
        prompt_resp["result"]["usage"],
        json!({
            "inputTokens": 1_000,
            "outputTokens": 200,
            "totalTokens": 1_700,
            "thoughtTokens": 40,
            "cachedReadTokens": 500,
        })
    );

    harness.finish().await
}

#[tokio::test]
async fn edit_and_write_tools_emit_diff_content_and_locations() -> Result<()> {
    let dir = TempDir::new()?;
    let default_cwd = dir.path().to_path_buf();

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_edit", "edit", json!({ "path": "src/lib.rs" })),
        tool_call_turn(
            "call_write",
            "write",
            json!({ "path": "new.txt", "content": "alpha\nbeta" }),
        ),
        text_turn("updated files"),
    ]));

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubDiffTool {
            name: "edit",
            start_line: Some(5),
            old_text: Some("line_a\nold_b\nline_c"),
            new_text: "line_a\nnew_b\nline_c",
            diff: indoc! {"
                @@ -4,3 +5,3 @@
                 line_a
                -old_b
                +new_b
                 line_c"
            },
        }));
        tools.register(Arc::new(StubDiffTool {
            name: "write",
            start_line: Some(1),
            old_text: None,
            new_text: "alpha\nbeta",
            diff: indoc! {"
                @@ -1,0 +1,2 @@
                +alpha
                +beta"
            },
        }));
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.session_mode = SessionMode::Yolo;
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| default_cwd.clone()))
            .wire(Arc::clone(&wire))
            .config(cfg)
            .tools(tools)
            .build();
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(2, &session_id, json!("edit and write"))
        .await?;

    let edit_start = harness.read().await?;
    assert_eq!(edit_start["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(
        edit_start["params"]["update"]["locations"],
        json!([{ "path": dir.path().join("src/lib.rs").display().to_string() }])
    );

    let edit_done = harness.read().await?;
    assert_eq!(
        edit_done["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(
        edit_done["params"]["update"]["content"],
        json!([{
            "type": "diff",
            "path": dir.path().join("src/lib.rs").display().to_string(),
            "oldText": "line_a\nold_b\nline_c",
            "newText": "line_a\nnew_b\nline_c",
        }])
    );
    assert_eq!(
        edit_done["params"]["update"]["locations"],
        json!([{ "path": dir.path().join("src/lib.rs").display().to_string(), "line": 5 }])
    );

    let write_start = harness.read().await?;
    assert_eq!(write_start["params"]["update"]["toolCallId"], "call_write");
    let write_done = harness.read().await?;
    assert_eq!(
        write_done["params"]["update"]["content"],
        json!([{
            "type": "diff",
            "path": dir.path().join("new.txt").display().to_string(),
            "oldText": null,
            "newText": "alpha\nbeta",
        }])
    );
    assert_eq!(
        write_done["params"]["update"]["locations"],
        json!([{ "path": dir.path().join("new.txt").display().to_string(), "line": 1 }])
    );

    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "updated files"
    );
    assert_eq!(harness.read().await?["id"], 2);

    harness.finish().await
}

struct StubBashTool;

#[async_trait]
impl ox_core::tools::Tool for StubBashTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "bash".into(),
            description: "Runs a stub shell command.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            display_arg: Some("command".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let cmd = args["command"].as_str().unwrap_or_default();
        Ok(ox_core::tools::ToolOutput::ok(format!("ran:{cmd}")))
    }
}

struct StubDiffTool {
    name: &'static str,
    start_line: Option<usize>,
    old_text: Option<&'static str>,
    new_text: &'static str,
    diff: &'static str,
}

#[async_trait]
impl ox_core::tools::Tool for StubDiffTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: self.name.into(),
            description: "Emits a structured diff display payload.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let path = args["path"].as_str().unwrap_or("file.txt");
        let mut block = json!({
            "type": "diff",
            "path": path,
            "new_text": self.new_text,
            "content": self.diff,
        });
        if let Some(start_line) = self.start_line {
            block["start_line"] = json!(start_line);
        }
        if let Some(old_text) = self.old_text {
            block["old_text"] = json!(old_text);
        }
        Ok(
            ox_core::tools::ToolOutput::ok(format!("updated {path}")).with_display(json!({
                "blocks": [block]
            })),
        )
    }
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
    let failing_config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(store));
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

    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store));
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
    assert_eq!(closed["result"], json!({}));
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
    assert_eq!(close_2["result"], json!({}));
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
    assert_eq!(close_resp["result"], json!({}));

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
    assert_eq!(responses[&12]["result"], json!({}));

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

fn collect_message_text(messages: &[Message]) -> String {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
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

    let config = AcpServerConfig::new(1024).with_session_store(Arc::clone(&store));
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

#[tokio::test]
async fn available_commands_update_emitted_across_lifecycle_and_plugin_restart() -> Result<()> {
    let dir = TempDir::new()?;
    let skills = make_test_skills(dir.path(), true)?;
    let plugins = Arc::new(PluginManager::from_clients(vec![
        connect_restartable_helper_plugin().await,
    ]));
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let (lifecycle_tx, lifecycle_rx) = tokio::sync::mpsc::unbounded_channel();
    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_session_store(Arc::clone(&store))
        .with_plugin_lifecycle_rx(lifecycle_rx);

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let cwd = dir.path().to_path_buf();
    let doctor: Arc<dyn DoctorRunner> = Arc::new(StubDoctorRunner {
        report: DoctorReport::default(),
    });
    let attach_doctor = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let attach_doctor_cb = Arc::clone(&attach_doctor);

    let mut harness = TestHarness::spawn_with_config(config, move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build()
            .with_skills(Arc::clone(&skills))
            .with_plugins(Arc::clone(&plugins));
        let mut session = AcpSession::new(agent);
        if attach_doctor_cb.load(std::sync::atomic::Ordering::SeqCst) {
            session = session.with_doctor_runner(Arc::clone(&doctor));
        }
        Ok(session)
    });

    harness.send_rpc(1, "session/new", Some(json!({}))).await?;
    let session_id = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    let new_cmds = harness
        .expect_available_commands_update(&session_id)
        .await?;
    assert_eq!(
        command_names(&new_cmds),
        [
            "compact",
            "context",
            "effort",
            "helper:ping",
            "mode",
            "model",
            "review"
        ]
    );

    attach_doctor.store(true, std::sync::atomic::Ordering::SeqCst);
    for (id, method) in [(2, "session/load"), (3, "session/resume")] {
        harness
            .send_rpc(id, method, Some(json!({ "sessionId": session_id })))
            .await?;
        assert_eq!(harness.read().await?["id"], id);
        let cmds = harness
            .expect_available_commands_update(&session_id)
            .await?;
        assert!(command_names(&cmds).contains(&"doctor"));
    }

    harness
        .send_rpc(4, "session/fork", Some(json!({ "sessionId": session_id })))
        .await?;
    let forked_id = harness.read().await?["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();
    let fork_cmds = harness.expect_available_commands_update(&forked_id).await?;
    assert!(command_names(&fork_cmds).contains(&"helper:ping"));

    lifecycle_tx
        .send(PluginLifecycleEvent::Restarted {
            plugin: "helper".into(),
        })
        .expect("send lifecycle event");
    assert_restarted_pong_updates(&mut harness, [&session_id, &forked_id]).await?;
    harness.send_rpc(5, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 5);
    harness.finish().await
}

#[tokio::test]
async fn immediate_slash_commands_execute_mid_turn_without_waiting_on_prompt_queue() -> Result<()> {
    let dir = TempDir::new()?;
    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
    let wire: Arc<dyn Wire> = Arc::new(WarmupThenChannelWire {
        warmup_usage: Mutex::new(Some(Usage {
            input_tokens: 12_000,
            output_tokens: 3_000,
            ..Usage::default()
        })),
        rx: Mutex::new(Some(ev_rx)),
    });
    let mut harness = spawn_mid_turn_slash_harness(dir.path().to_path_buf(), wire).await;

    let session_id = harness.new_session(1).await?;
    harness
        .send_prompt(10, &session_id, json!("warmup"))
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "warmed"
    );
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "usage_update"
    );
    assert_eq!(harness.read().await?["id"], 10);

    harness
        .send_prompt(2, &session_id, json!("slow in-flight turn"))
        .await?;
    ev_tx
        .send(ResponseEvent::TextDelta("working...".into()))
        .await
        .expect("send partial");
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "working..."
    );

    let ctx = send_prompt_and_read_reply(&mut harness, 3, &session_id, "/context", &[]).await?;
    assert!(ctx.contains("15.0K / 100.0K (15.0%)"), "{ctx}");
    let doc = send_prompt_and_read_reply(&mut harness, 4, &session_id, "/doctor", &[]).await?;
    assert!(doc.contains("All checks nominal"), "{doc}");
    for (id, cmd, updates, expected) in [
        (
            5,
            "/mode plan",
            &["current_mode_update", "config_option_update"][..],
            "Session mode set to `plan`.",
        ),
        (
            6,
            "/effort high",
            &["config_option_update"][..],
            "Reasoning effort set to `high`.",
        ),
        (
            7,
            "/model plain",
            &["config_option_update"][..],
            "Active model set to `plain`.",
        ),
        (8, "/dash:status", &[][..], "Dashboard: healthy"),
    ] {
        assert_eq!(
            send_prompt_and_read_reply(&mut harness, id, &session_id, cmd, updates).await?,
            expected
        );
    }

    ev_tx
        .send(ResponseEvent::TextDelta("slow reply".into()))
        .await
        .expect("send text");
    ev_tx
        .send(ResponseEvent::Done(StopReason::EndTurn))
        .await
        .expect("send done");
    drop(ev_tx);
    assert_eq!(
        harness.read().await?["params"]["update"]["content"]["text"],
        "slow reply"
    );
    let slow_done = harness.read().await?;
    assert_eq!(
        (&slow_done["id"], &slow_done["result"]["stopReason"]),
        (&json!(2), &json!("end_turn"))
    );

    harness.send_rpc(9, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 9);
    harness.finish().await
}

async fn spawn_mid_turn_slash_harness(cwd: PathBuf, wire: Arc<dyn Wire>) -> TestHarness {
    let resolver = make_test_model_resolver(Arc::clone(&wire));
    let doctor: Arc<dyn DoctorRunner> = Arc::new(StubDoctorRunner {
        report: DoctorReport {
            checks: vec![DoctorCheck {
                name: "config".into(),
                status: DoctorCheckStatus::Pass,
                summary: "All checks nominal".into(),
                details: vec![],
            }],
        },
    });
    let plugins = connect_dash_display_plugin().await;

    TestHarness::spawn_with_factory(move |req| {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.context_window = Some(100_000);
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .config(cfg)
            .build()
            .with_plugins(Arc::clone(&plugins));
        Ok(AcpSession::new(agent)
            .with_model_resolver(Arc::clone(&resolver))
            .with_active_model_key("primary")
            .with_doctor_runner(Arc::clone(&doctor)))
    })
}

struct WarmupThenChannelWire {
    warmup_usage: Mutex<Option<Usage>>,
    rx: Mutex<Option<tokio::sync::mpsc::Receiver<ResponseEvent>>>,
}

#[async_trait]
impl Wire for WarmupThenChannelWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        if let Some(usage) = self.warmup_usage.lock().expect("lock warmup").take() {
            return Ok(Box::pin(stream::iter(vec![
                Ok(ResponseEvent::TextDelta("warmed".into())),
                Ok(ResponseEvent::Usage(usage)),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ])));
        }
        let rx = self
            .rx
            .lock()
            .expect("lock rx")
            .take()
            .expect("in-flight turn");
        let stream = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|ev| (Ok(ev), rx))
        });
        Ok(Box::pin(stream))
    }
}

#[tokio::test]
async fn immediate_slash_commands_report_status_and_validation_errors() -> Result<()> {
    let dir = TempDir::new()?;
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let resolver = make_test_model_resolver(Arc::clone(&wire));
    let cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build();
        Ok(AcpSession::new(agent)
            .with_model_resolver(Arc::clone(&resolver))
            .with_active_model_key("primary"))
    });

    let session_id = harness.new_session(1).await?;

    let cases = [
        (
            2,
            "mode status",
            "/mode",
            &[][..],
            "Current mode: `manual` (available: `manual`, `plan`, `yolo`)",
        ),
        (
            3,
            "model status",
            "/model",
            &[][..],
            "Current model: `primary` (available: `plain`, `primary`)",
        ),
        (
            4,
            "effort status",
            "/effort",
            &[][..],
            "Current reasoning effort: `default` (available: `default`, `low`, `medium`, `high`)",
        ),
        (
            5,
            "switch to plain model",
            "/model plain",
            &["config_option_update"][..],
            "Active model set to `plain`.",
        ),
        (
            6,
            "effort unsupported status",
            "/effort",
            &[][..],
            "Model `test-model-alt` does not support reasoning effort",
        ),
    ];

    for (id, label, command, expected_updates, expected) in cases {
        let reply =
            send_prompt_and_read_reply(&mut harness, id, &session_id, command, expected_updates)
                .await?;
        assert_eq!(reply, expected, "case `{label}`");
    }

    let error_cases = [
        (7, "invalid mode", "/mode bogus", "bogus"),
        (8, "invalid model", "/model bogus", "bogus"),
        (
            9,
            "effort on unsupported model",
            "/effort bogus",
            "does not support reasoning effort",
        ),
    ];

    for (id, label, command, expected_fragment) in error_cases {
        let reply = send_prompt_and_read_reply(&mut harness, id, &session_id, command, &[]).await?;
        assert!(
            reply.contains(expected_fragment),
            "case `{label}`: expected `{expected_fragment}` in `{reply}`"
        );
    }

    let switched_back = send_prompt_and_read_reply(
        &mut harness,
        10,
        &session_id,
        "/model primary",
        &["config_option_update"],
    )
    .await?;
    assert_eq!(switched_back, "Active model set to `primary`.");

    let effort_err =
        send_prompt_and_read_reply(&mut harness, 11, &session_id, "/effort bogus", &[]).await?;
    assert!(
        effort_err.contains("bogus"),
        "case `invalid effort`: expected `bogus` in `{effort_err}`"
    );

    harness.send_rpc(12, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 12);
    harness.finish().await
}

#[tokio::test]
async fn model_switch_updates_provider_in_context() -> Result<()> {
    let dir = TempDir::new()?;
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let resolver = make_two_provider_model_resolver(Arc::clone(&wire));
    let cwd = dir.path().to_path_buf();

    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| cwd.clone()))
            .wire(Arc::clone(&wire))
            .build();
        Ok(AcpSession::new(agent)
            .with_model_resolver(Arc::clone(&resolver))
            .with_active_model_key("primary")
            .with_provider("test-provider"))
    });

    let session_id = harness.new_session(1).await?;
    let before = send_prompt_and_read_reply(&mut harness, 2, &session_id, "/context", &[]).await?;
    assert!(before.contains("(test-provider)"), "{before}");

    let switched = send_prompt_and_read_reply(
        &mut harness,
        3,
        &session_id,
        "/model secondary",
        &["config_option_update"],
    )
    .await?;
    assert_eq!(switched, "Active model set to `secondary`.");

    let after = send_prompt_and_read_reply(&mut harness, 4, &session_id, "/context", &[]).await?;
    assert!(after.contains("(alt-provider)"), "{after}");

    harness.send_rpc(5, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 5);
    harness.finish().await
}

#[tokio::test]
async fn in_flight_compact_allows_immediate_commands_and_cancellation() -> Result<()> {
    let dir = TempDir::new()?;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_slot = Arc::new(Mutex::new(Some(started_tx)));
    let mut compact_manifest = PluginManifest::new("compactor", "0.1.0");
    compact_manifest.compaction = true;
    let compactor = Arc::new(
        ScriptedPlugin::new(compact_manifest)
            .on_request("compaction/compact", move |_| {
                if let Some(tx) = started_slot.lock().expect("lock started").take() {
                    _ = tx.send(());
                }
                ScriptedReply::Hang
            })
            .connect()
            .await
            .expect("connect hanging compactor"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![compactor]));
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("turn 1"),
        text_turn("turn 2"),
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

    let session_id = harness.new_session(1).await?;
    for (id, text) in [(2, "first"), (3, "second")] {
        _ = send_prompt_and_read_reply(&mut harness, id, &session_id, text, &[]).await?;
    }

    harness
        .send_prompt(4, &session_id, json!("/compact"))
        .await?;
    started_rx.await.expect("compaction started");

    let ctx = send_prompt_and_read_reply(&mut harness, 5, &session_id, "/context", &[]).await?;
    assert!(ctx.contains("Context"), "{ctx}");

    harness
        .send_rpc(6, "$/cancel_request", Some(json!({ "requestId": 4 })))
        .await?;
    let cancel_ack = harness.read().await?;
    assert_eq!(cancel_ack["id"], 6);
    let compact_resp = harness.read().await?;
    assert_eq!(
        (&compact_resp["id"], &compact_resp["result"]["stopReason"]),
        (&json!(4), &json!("cancelled"))
    );

    harness.send_rpc(7, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 7);
    harness.finish().await
}

#[tokio::test]
async fn queued_compact_skill_plugin_prompt_and_path_passthrough() -> Result<()> {
    let dir = TempDir::new()?;
    let skills = make_test_skills(dir.path(), false)?;
    let plugins = connect_compact_and_prompt_plugins().await;
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("turn 1 reply"),
        text_turn("turn 2 reply"),
        text_turn("skill reply"),
        text_turn("plugin prompt reply"),
        text_turn("path reply"),
    ]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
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
            .wire(Arc::clone(&wire_dyn))
            .config(cfg)
            .build()
            .with_skills(Arc::clone(&skills))
            .with_plugins(Arc::clone(&plugins));
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;
    for (id, text) in [(2, "first turn"), (3, "second turn")] {
        harness.send_prompt(id, &session_id, json!(text)).await?;
        _ = harness.read().await?;
        assert_eq!(harness.read().await?["id"], id);
    }

    let compact_text = send_prompt_and_read_reply(
        &mut harness,
        4,
        &session_id,
        "/compact keep key facts",
        &["agent_thought_chunk"],
    )
    .await?;
    assert!(compact_text.contains("Compacted conversation:"));

    let image = json!({ "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" });
    for (id, prompt, expected_reply) in [
        (
            5,
            json!([{ "type": "text", "text": "/review src/lib.rs" }, image.clone()]),
            "skill reply",
        ),
        (
            6,
            json!([{ "type": "text", "text": "/helper:draft release notes" }, image]),
            "plugin prompt reply",
        ),
        (7, json!("/Users/example/path"), "path reply"),
    ] {
        harness.send_prompt(id, &session_id, prompt).await?;
        assert_eq!(
            harness.read().await?["params"]["update"]["content"]["text"],
            expected_reply
        );
        assert_eq!(harness.read().await?["id"], id);
    }

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 5);
    let skill_msg = recorded[2].messages.last().expect("skill user message");
    assert_eq!(skill_msg.content.len(), 2);
    assert!(matches!(
        &skill_msg.content[0],
        ContentBlock::Text { text } if text.contains("Check correctness and edge cases.") && text.contains("src/lib.rs")
    ));
    assert!(matches!(
        &skill_msg.content[1],
        ContentBlock::Attachment { media_type, .. } if media_type == "image/png"
    ));

    let plugin_msg = recorded[3].messages.last().expect("plugin user message");
    assert_eq!(plugin_msg.content.len(), 2);
    assert!(matches!(
        &plugin_msg.content[0],
        ContentBlock::Text { text } if text == "Drafted prompt for release notes"
    ));
    assert!(matches!(
        &plugin_msg.content[1],
        ContentBlock::Attachment { media_type, .. } if media_type == "image/png"
    ));

    assert_eq!(
        recorded[4]
            .messages
            .last()
            .expect("path user message")
            .content,
        vec![ContentBlock::Text {
            text: "/Users/example/path".to_owned(),
        }]
    );

    harness.send_rpc(8, "shutdown", None).await?;
    assert_eq!(harness.read().await?["id"], 8);
    harness.finish().await
}

struct StubDoctorRunner {
    report: DoctorReport,
}

#[async_trait]
impl DoctorRunner for StubDoctorRunner {
    async fn run(&self) -> std::result::Result<DoctorReport, String> {
        Ok(self.report.clone())
    }
}

fn make_test_skills(root: &std::path::Path, include_hidden: bool) -> Result<Arc<SkillRegistry>> {
    let skills_root = root.join("skills");
    let visible_dir = skills_root.join("review");
    std::fs::create_dir_all(&visible_dir)?;
    std::fs::write(
        visible_dir.join(SKILL_FILENAME),
        indoc! {"
            ---
            name: review
            description: Review code changes
            user-invocable: true
            ---
            Check correctness and edge cases.
        "},
    )?;
    if include_hidden {
        let hidden_dir = skills_root.join("internal");
        std::fs::create_dir_all(&hidden_dir)?;
        std::fs::write(
            hidden_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: internal
                description: Internal helper
                user-invocable: false
                ---
                Internal only.
            "},
        )?;
    }
    Ok(Arc::new(SkillRegistry::discover(&[skills_root])))
}

async fn connect_restartable_helper_plugin() -> Arc<ox_core::plugin::PluginClient> {
    let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let list_calls_cb = Arc::clone(&list_calls);
    let mut manifest = PluginManifest::new("helper", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "ping".into(),
        description: "Ping helper".into(),
        default_keybinding: None,
        arguments: vec![],
    });
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/list", move |_| {
                let n = list_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut cmds = vec![json!({
                    "name": "ping",
                    "description": "Ping helper",
                    "arguments": []
                })];
                if n >= 4 {
                    cmds.push(json!({
                        "name": "pong",
                        "description": "Added after restart",
                        "arguments": [{ "name": "target", "required": true }]
                    }));
                }
                ScriptedReply::Result(json!({ "commands": cmds }))
            })
            .connect()
            .await
            .expect("connect helper plugin"),
    )
}

fn command_names(commands: &Value) -> Vec<&str> {
    commands
        .as_array()
        .expect("commands array")
        .iter()
        .map(|c| c["name"].as_str().expect("name"))
        .collect()
}

async fn assert_restarted_pong_updates(
    harness: &mut TestHarness,
    expected_sessions: [&str; 2],
) -> Result<()> {
    let mut refreshed = Vec::new();
    for _ in 0..2 {
        let frame = harness.read().await?;
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        let cmds = &frame["params"]["update"]["availableCommands"];
        assert!(command_names(cmds).contains(&"helper:pong"));
        let pong = cmds
            .as_array()
            .expect("commands")
            .iter()
            .find(|c| c["name"] == "helper:pong")
            .expect("helper:pong");
        assert_eq!(pong["input"]["hint"], "<target>");
        refreshed.push(
            frame["params"]["sessionId"]
                .as_str()
                .expect("sid")
                .to_owned(),
        );
    }
    for sid in expected_sessions {
        assert!(refreshed.iter().any(|seen| seen == sid));
    }
    Ok(())
}

async fn send_prompt_and_read_reply(
    harness: &mut TestHarness,
    id: u64,
    session_id: &str,
    command: &str,
    expected_prefix_updates: &[&str],
) -> Result<String> {
    harness.send_prompt(id, session_id, json!(command)).await?;
    for &expected_update in expected_prefix_updates {
        let frame = harness.read().await?;
        assert_eq!(frame["params"]["update"]["sessionUpdate"], expected_update);
    }
    let chunk = harness.read().await?;
    assert_eq!(
        chunk["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let text = chunk["params"]["update"]["content"]["text"]
        .as_str()
        .expect("chunk text")
        .to_owned();
    let done = harness.read().await?;
    assert_eq!(
        (&done["id"], &done["result"]["stopReason"]),
        (&json!(id), &json!("end_turn"))
    );
    Ok(text)
}

async fn connect_dash_display_plugin() -> Arc<PluginManager> {
    let mut manifest = PluginManifest::new("dash", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "status".into(),
        description: "Show status".into(),
        default_keybinding: None,
        arguments: vec![],
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/invoke", |_| {
                ScriptedReply::Result(json!({
                    "content": "Dashboard: healthy",
                    "mode": "markdown"
                }))
            })
            .connect()
            .await
            .expect("connect dash plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![plugin]))
}

async fn connect_compact_and_prompt_plugins() -> Arc<PluginManager> {
    let mut compact_manifest = PluginManifest::new("compactor", "0.1.0");
    compact_manifest.compaction = true;
    let compactor = Arc::new(
        ScriptedPlugin::new(compact_manifest)
            .on_request("compaction/compact", |_| {
                ScriptedReply::Result(json!({ "summary": "Manual summary of history" }))
            })
            .connect()
            .await
            .expect("connect compactor"),
    );

    let mut helper_manifest = PluginManifest::new("helper", "0.1.0");
    helper_manifest.commands.push(PluginCommand {
        name: "draft".into(),
        description: "Draft a response".into(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "topic".into(),
            description: None,
            required: false,
        }],
    });
    let helper = Arc::new(
        ScriptedPlugin::new(helper_manifest)
            .on_request("command/invoke", |params| {
                let args = params["args"].as_str().unwrap_or("");
                ScriptedReply::Result(json!({
                    "content": format!("Drafted prompt for {args}"),
                    "mode": "prompt"
                }))
            })
            .connect()
            .await
            .expect("connect helper"),
    );
    Arc::new(PluginManager::from_clients(vec![compactor, helper]))
}

fn make_two_provider_model_resolver(wire: Arc<dyn Wire>) -> Arc<ConfigModelResolver> {
    let mut providers = BTreeMap::new();
    for name in ["test-provider", "alt-provider"] {
        providers.insert(
            name.to_owned(),
            ProviderConfig {
                wire: ProviderWire::OpenAi,
                base_url: Some("https://example.com/v1".to_owned()),
                api_key: Some("test-key".to_owned()),
                api_key_file: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
        );
    }
    let mut models = BTreeMap::new();
    models.insert(
        "primary".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    models.insert(
        "secondary".to_owned(),
        ModelConfig {
            provider: "alt-provider".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        display_name: Some(TEST_MODEL.to_owned()),
        provider: Some("test-provider".to_owned()),
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        pricing: None,
        catalog_model: None,
    };
    Arc::new(ConfigModelResolver::new(
        wire,
        Some("test-provider".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        ModelCatalog::default(),
    ))
}

struct GatedTool {
    started: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    release: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
}

#[async_trait]
impl ox_core::tools::Tool for GatedTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "gate_tool".into(),
            description: "Waits until released by test.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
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
        let rx = self.release.lock().expect("lock release").take();
        if let Some(rx) = rx {
            _ = rx.await;
        }
        Ok(ox_core::tools::ToolOutput::ok("released"))
    }
}

fn session_end_marker_hooks(marker: &std::path::Path) -> HookRunner {
    HookRunner::new(vec![HookConfig {
        event: HookEvent::SessionEnd,
        matchers: Vec::new(),
        command: vec![
            "sh".to_owned(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_end.sh").to_owned(),
            marker.display().to_string(),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }])
}

struct TestHarness {
    client_tx: Option<DuplexStream>,
    client_rx: BufReader<DuplexStream>,
    server_task: JoinHandle<Result<()>>,
}

impl TestHarness {
    fn spawn_with_factory<F>(factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        Self::spawn_with_limit(AttachmentsConfig::default().max_bytes, factory)
    }

    fn spawn_with_limit<F>(attachment_max_bytes: usize, factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        Self::spawn_with_config(AcpServerConfig::new(attachment_max_bytes), factory)
    }

    fn spawn_with_config<F>(config: AcpServerConfig, mut factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        let (client_tx, server_rx) = duplex(16 * 1024);
        let (server_tx, client_rx) = duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            serve_stdio(server_rx, server_tx, config, move |req| {
                let res = factory(req);
                async move { res }
            })
            .await
        });
        Self {
            client_tx: Some(client_tx),
            client_rx: BufReader::new(client_rx),
            server_task,
        }
    }

    fn spawn_with_store(
        store: Arc<Mutex<SessionStore>>,
        wire: Arc<dyn Wire>,
        default_cwd: PathBuf,
    ) -> Self {
        let config =
            AcpServerConfig::new(AttachmentsConfig::default().max_bytes).with_session_store(store);
        Self::spawn_with_config(config, move |req| {
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        })
    }

    fn spawn_with_wire(wire: Arc<dyn Wire>, default_cwd: PathBuf) -> Self {
        Self::spawn_with_factory(move |req| {
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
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
            serve_stdio(
                counting_rx,
                server_tx,
                AcpServerConfig::new(max_bytes),
                move |req| {
                    let wire = Arc::clone(&wire);
                    let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
                    async move { Ok(AcpSession::new(make_agent(wire, cwd))) }
                },
            )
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
        let session_id = resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        _ = self.expect_available_commands_update(&session_id).await?;
        Ok(session_id)
    }

    async fn expect_available_commands_update(&mut self, session_id: &str) -> Result<Value> {
        let frame = self.read().await?;
        assert_eq!(frame["method"], "session/update");
        assert_eq!(frame["params"]["sessionId"], session_id);
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        Ok(frame["params"]["update"]["availableCommands"].clone())
    }

    async fn send_set_config_option(
        &mut self,
        id: u64,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<()> {
        self.send_rpc(
            id,
            "session/set_config_option",
            Some(json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            })),
        )
        .await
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

    async fn send_permission_outcome(&mut self, id: &str, option_id: &str) -> Result<()> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": { "outcome": "selected", "optionId": option_id }
            }
        }))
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

fn make_test_model_resolver(wire: Arc<dyn Wire>) -> Arc<ConfigModelResolver> {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "test-model"
        name = "Primary Test"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 16384
        supports_reasoning = true
        supported_efforts = ["low", "medium", "high"]

        [[models]]
        id = "test-model-alt"
        name = "Plain Alt"
        provider_wire = "openai"
        context_window = 64000
        max_output_tokens = 8192
        supports_reasoning = false
    "#})
    .expect("parse catalog");

    let mut providers = BTreeMap::new();
    providers.insert(
        "test-provider".to_owned(),
        ProviderConfig {
            wire: ProviderWire::OpenAi,
            base_url: Some("https://example.com/v1".to_owned()),
            api_key: Some("test-key".to_owned()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        },
    );

    let mut models = BTreeMap::new();
    models.insert(
        "primary".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    models.insert(
        "plain".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );

    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: Some("Primary Test".to_owned()),
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
    };

    Arc::new(ConfigModelResolver::new(
        wire,
        Some("test-provider".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        catalog,
    ))
}

struct StubWriteTool;

#[async_trait]
impl ox_core::tools::Tool for StubWriteTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "write_stub".into(),
            description: "Mutating stub tool for mode tests.".into(),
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
        Ok(ox_core::tools::ToolOutput::ok("written"))
    }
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

struct TwoPhaseWire {
    first_reply: Mutex<Option<String>>,
    second_rx: Mutex<Option<tokio::sync::mpsc::Receiver<ResponseEvent>>>,
    third_reply: Mutex<Option<String>>,
}

#[async_trait]
impl Wire for TwoPhaseWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        if let Some(reply) = self.first_reply.lock().expect("lock first").take() {
            return Ok(Box::pin(stream::iter(vec![
                Ok(ResponseEvent::TextDelta(reply)),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ])));
        }
        if let Some(rx) = self.second_rx.lock().expect("lock second").take() {
            let stream = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|ev| (Ok(ev), rx))
            });
            return Ok(Box::pin(stream));
        }
        let reply = self
            .third_reply
            .lock()
            .expect("lock third")
            .take()
            .expect("third turn");
        Ok(Box::pin(stream::iter(vec![
            Ok(ResponseEvent::TextDelta(reply)),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])))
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

    // Closing session A releases A's lease once its worker exits while keeping session B leased.
    let mut released_a = false;
    for _ in 0..50 {
        let live = lease_dir.probe_live_readonly()?;
        if !live.contains(&session_a) {
            assert!(
                live.contains(&session_b),
                "closing session A must not drop session B's lease"
            );
            released_a = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(released_a, "closed session A should release its lease");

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
