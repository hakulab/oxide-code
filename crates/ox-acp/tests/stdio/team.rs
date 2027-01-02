//! Background subagent orchestration, `team_update` streaming, permission scoping, and teardown
//! tests for `ox-acp`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use ox_acp::AcpSession;
use ox_core::agent::{Agent, PermissionHandler, steering_channel};
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::permissions::SessionMode;
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool, TeamHandle};
use ox_core::test_support::{AgentTestBuilder, ScriptedWire, TEST_MODEL, events_turn, text_turn};
use ox_core::tools::ToolRegistry;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::support::{StubBashTool, TestHarness};

#[tokio::test]
async fn background_subagent_streams_structured_team_updates_and_delivers_peer_mail() {
    let dir = TempDir::new().expect("temp dir");
    let root_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "tc-bg-1".to_owned(),
                name: "invoke_subagent".to_owned(),
                arguments: json!({
                    "prompt": "inspect crate",
                    "background": true,
                    "name": "worker-1",
                    "description": "check crate",
                }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("spawned worker"),
        text_turn("handled mail"),
        text_turn("no duplicate mail"),
    ]));
    let child_wire: Arc<dyn Wire> =
        Arc::new(ScriptedWire::from_turns([text_turn("done inspecting")]));

    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
        let (session, _) = build_team_session(
            Arc::clone(&root_wire),
            Arc::clone(&child_wire),
            cwd,
            SessionMode::Yolo,
            req.permission_handler,
            req.subagent_permission_handler,
        );
        Ok(session)
    });

    let session_id = initialize_team_session(&mut harness, true).await;
    harness
        .send_prompt(3, &session_id, json!("start background task"))
        .await
        .expect("send prompt");

    let mut prompt_done = false;
    let mut saw_spawned = false;
    let mut saw_text_delta = false;
    let mut saw_completed = false;

    timeout(Duration::from_secs(5), async {
        while !(prompt_done && saw_spawned && saw_text_delta && saw_completed) {
            let frame = harness.read().await.expect("read frame");
            if frame.get("id") == Some(&json!(3)) {
                assert_eq!(frame["result"]["stopReason"], "end_turn");
                prompt_done = true;
                continue;
            }
            if frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "team_update"
            {
                let update = &frame["params"]["update"];
                match update["event"].as_str() {
                    Some("spawned") => {
                        assert_eq!(update["name"], "worker-1");
                        assert_eq!(update["description"], "check crate");
                        assert_eq!(update["lifecycle"], "one_shot");
                        assert_eq!(update["state"], "running");
                        saw_spawned = true;
                    }
                    Some("agent_event")
                        if update["kind"] == "text_delta"
                            && update["text"] == "done inspecting" =>
                    {
                        assert_eq!(update["name"], "worker-1");
                        saw_text_delta = true;
                    }
                    Some("state_changed") if update["state"] == "completed" => {
                        assert_eq!(update["name"], "worker-1");
                        assert_eq!(update["turns"], 1);
                        saw_completed = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for structured team updates");

    // A follow-up prompt replays and injects the unread peer mail once, then prunes it.
    assert_eq!(
        run_prompt_and_count_steering(&mut harness, 4, &session_id, "check mail").await,
        1,
        "peer mail should be injected on the next root turn"
    );
    assert_eq!(
        run_prompt_and_count_steering(&mut harness, 5, &session_id, "verify pruned").await,
        0,
        "injected peer mail should be pruned from the mailbox inbox"
    );

    harness.shutdown(6).await.expect("shutdown");
}

#[tokio::test]
async fn background_subagent_falls_back_to_thought_chunks_without_team_capability() {
    let dir = TempDir::new().expect("temp dir");
    let root_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "tc-bg-fb".to_owned(),
                name: "invoke_subagent".to_owned(),
                arguments: json!({
                    "prompt": "inspect crate",
                    "background": true,
                    "name": "worker-fb",
                    "description": "fallback test",
                }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("spawned"),
    ]));
    let child_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([text_turn(
        "should not appear in fallback thought stream",
    )]));

    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
        let (session, _) = build_team_session(
            Arc::clone(&root_wire),
            Arc::clone(&child_wire),
            cwd,
            SessionMode::Yolo,
            req.permission_handler,
            req.subagent_permission_handler,
        );
        Ok(session)
    });

    let session_id = initialize_team_session(&mut harness, false).await;
    harness
        .send_prompt(3, &session_id, json!("start background task"))
        .await
        .expect("send prompt");

    let mut prompt_done = false;
    let mut saw_spawned_thought = false;
    let mut saw_completed_thought = false;

    timeout(Duration::from_secs(5), async {
        while !(prompt_done && saw_spawned_thought && saw_completed_thought) {
            let frame = harness.read().await.expect("read frame");
            if frame.get("id") == Some(&json!(3)) {
                assert_eq!(frame["result"]["stopReason"], "end_turn");
                prompt_done = true;
                continue;
            }
            if frame["method"] == "session/update" {
                let update = &frame["params"]["update"];
                assert_ne!(
                    update["sessionUpdate"], "team_update",
                    "unstructured client must not receive team_update"
                );
                if update["sessionUpdate"] == "agent_thought_chunk" {
                    let text = update["content"]["text"].as_str().unwrap_or_default();
                    assert!(
                        !text.contains("should not appear"),
                        "fallback must omit incremental subagent text deltas: {text}"
                    );
                    if text.contains("[team] Spawned worker-fb") {
                        saw_spawned_thought = true;
                    }
                    if text.contains("[team] worker-fb completed.") {
                        saw_completed_thought = true;
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for fallback team thought chunks");

    harness.shutdown(4).await.expect("shutdown");
}

#[tokio::test]
async fn background_subagent_permission_survives_root_prompt_completion() {
    let dir = TempDir::new().expect("temp dir");
    let root_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "tc-spawn".to_owned(),
                name: "invoke_subagent".to_owned(),
                arguments: json!({
                    "prompt": "run shell command",
                    "background": true,
                    "name": "perm-worker",
                }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("root turn complete"),
    ]));
    let child_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "child-bash-1".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({ "command": "echo hi" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("bash succeeded"),
    ]));

    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
        let (session, _) = build_team_session(
            Arc::clone(&root_wire),
            Arc::clone(&child_wire),
            cwd,
            SessionMode::Manual,
            req.permission_handler,
            req.subagent_permission_handler,
        );
        Ok(session)
    });

    let session_id = initialize_team_session(&mut harness, true).await;
    harness
        .send_prompt(3, &session_id, json!("spawn bash worker"))
        .await
        .expect("send prompt");

    let child_perm_id = wait_for_prompt_done_and_child_bash_perm(&mut harness, 3).await;

    // Approve the subagent permission AFTER the root prompt has already finished.
    harness
        .send_permission_outcome(&child_perm_id, "allow_once")
        .await
        .expect("approve child bash");

    wait_for_subagent_bash_completed(&mut harness).await;
    harness.shutdown(4).await.expect("shutdown");
}

#[tokio::test]
async fn cancel_request_preserves_pending_background_subagent_permission() {
    let dir = TempDir::new().expect("temp dir");
    let root_wire: Arc<dyn Wire> = Arc::new(SpawnThenBlockWire {
        spawned: AtomicBool::new(false),
    });
    let child_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "child-bash-cancel".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({ "command": "echo survived" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("bash succeeded after root cancel"),
    ]));

    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
        let (session, _) = build_team_session(
            Arc::clone(&root_wire),
            Arc::clone(&child_wire),
            cwd,
            SessionMode::Manual,
            req.permission_handler,
            req.subagent_permission_handler,
        );
        Ok(session)
    });

    let session_id = initialize_team_session(&mut harness, true).await;
    harness
        .send_prompt(3, &session_id, json!("spawn and wait"))
        .await
        .expect("send prompt");

    let child_perm_id = timeout(Duration::from_secs(5), async {
        loop {
            let frame = harness.read().await.expect("read frame");
            if frame["method"] == "session/request_permission" {
                let req_id = frame["id"].as_str().expect("permission id").to_owned();
                let title = frame["params"]["toolCall"]["title"]
                    .as_str()
                    .unwrap_or_default();
                if title.starts_with("invoke_subagent") {
                    harness
                        .send_permission_outcome(&req_id, "allow_once")
                        .await
                        .expect("approve invoke_subagent");
                } else if title.starts_with("bash") {
                    break req_id;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for subagent permission");

    // Cancel only the active root prompt while the subagent permission is still pending.
    harness
        .send_rpc(4, "$/cancel_request", Some(json!({ "requestId": 3 })))
        .await
        .expect("send $/cancel_request");
    timeout(Duration::from_secs(5), async {
        loop {
            let frame = harness.read().await.expect("read cancel frame");
            if frame.get("id") == Some(&json!(3)) {
                assert_eq!(frame["result"]["stopReason"], "cancelled");
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for cancelled root prompt");

    harness
        .send_permission_outcome(&child_perm_id, "allow_once")
        .await
        .expect("approve subagent bash after root cancel");
    wait_for_subagent_bash_completed(&mut harness).await;
    harness.shutdown(5).await.expect("shutdown");
}

#[tokio::test]
async fn session_close_tears_down_background_subagent_blocked_on_permission() {
    let (_dir, mut harness, session_id, team_slot) =
        spawn_session_with_blocked_subagent_permission().await;

    harness
        .send_rpc(
            10,
            "session/close",
            Some(json!({ "sessionId": session_id })),
        )
        .await
        .expect("send session/close");

    timeout(Duration::from_secs(5), async {
        loop {
            let frame = harness.read().await.expect("read close frame");
            if frame.get("id") == Some(&json!(10)) {
                assert_eq!(
                    frame["result"],
                    json!({ "closed": true, "detached": false, "remainingClients": 0 })
                );
                break;
            }
        }
    })
    .await
    .expect("session/close must not deadlock on pending subagent permission");

    let team = team_slot
        .lock()
        .expect("lock team slot")
        .clone()
        .expect("team captured");
    assert!(
        team.snapshots().iter().all(|s| !matches!(
            s.state,
            ox_core::subagent::TeammateState::Running | ox_core::subagent::TeammateState::Waiting
        )),
        "all background subagents must be stopped after session/close"
    );

    harness.shutdown(11).await.expect("shutdown");
}

#[tokio::test]
async fn shutdown_tears_down_background_subagent_blocked_on_permission() {
    let (_dir, harness, _session_id, team_slot) =
        spawn_session_with_blocked_subagent_permission().await;

    timeout(Duration::from_secs(5), harness.shutdown(10))
        .await
        .expect("shutdown must not deadlock on pending subagent permission")
        .expect("shutdown result");

    let team = team_slot
        .lock()
        .expect("lock team slot")
        .clone()
        .expect("team captured");
    assert!(
        team.snapshots().iter().all(|s| !matches!(
            s.state,
            ox_core::subagent::TeammateState::Running | ox_core::subagent::TeammateState::Waiting
        )),
        "all background subagents must be stopped after shutdown"
    );
}

async fn initialize_team_session(harness: &mut TestHarness, structured_team: bool) -> String {
    let params = if structured_team {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": { "session": { "team": true } },
        })
    } else {
        json!({ "protocolVersion": 1 })
    };
    harness
        .send_rpc(1, "initialize", Some(params))
        .await
        .expect("send initialize");
    let init_resp = harness.read().await.expect("read initialize");
    assert_eq!(init_resp["id"], 1);
    harness.new_session(2).await.expect("new session")
}

async fn run_prompt_and_count_steering(
    harness: &mut TestHarness,
    id: u64,
    session_id: &str,
    prompt: &str,
) -> usize {
    harness
        .send_prompt(id, session_id, json!(prompt))
        .await
        .expect("send follow-up prompt");
    let mut count = 0usize;
    loop {
        let frame = harness.read().await.expect("read follow-up frame");
        if frame.get("id") == Some(&json!(id)) {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
        if frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "steering_injected"
        {
            count += 1;
        }
    }
    count
}

async fn wait_for_prompt_done_and_child_bash_perm(
    harness: &mut TestHarness,
    prompt_id: u64,
) -> String {
    let mut prompt_done = false;
    let mut child_perm_id: Option<String> = None;
    timeout(Duration::from_secs(5), async {
        while !(prompt_done && child_perm_id.is_some()) {
            let frame = harness.read().await.expect("read frame");
            if frame.get("id") == Some(&json!(prompt_id)) {
                assert_eq!(frame["result"]["stopReason"], "end_turn");
                prompt_done = true;
                continue;
            }
            if frame["method"] == "session/request_permission" {
                let req_id = frame["id"].as_str().expect("permission id").to_owned();
                let title = frame["params"]["toolCall"]["title"]
                    .as_str()
                    .unwrap_or_default();
                if title.starts_with("invoke_subagent") {
                    harness
                        .send_permission_outcome(&req_id, "allow_once")
                        .await
                        .expect("approve invoke_subagent");
                } else {
                    assert!(
                        title.starts_with("bash"),
                        "expected bash permission from subagent, got {title}"
                    );
                    child_perm_id = Some(req_id);
                }
            }
        }
    })
    .await
    .expect("timed out waiting for root turn completion and subagent permission");
    child_perm_id.expect("captured child permission id")
}

async fn wait_for_subagent_bash_completed(harness: &mut TestHarness) {
    let mut saw_tool_ok = false;
    let mut saw_completed = false;
    timeout(Duration::from_secs(5), async {
        while !(saw_tool_ok && saw_completed) {
            let frame = harness.read().await.expect("read post-approval frame");
            if frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "team_update"
            {
                let update = &frame["params"]["update"];
                if update["event"] == "agent_event"
                    && update["kind"] == "tool_result"
                    && update["toolName"] == "bash"
                {
                    assert_eq!(update["isError"], false);
                    saw_tool_ok = true;
                }
                if update["event"] == "state_changed" && update["state"] == "completed" {
                    saw_completed = true;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for approved subagent completion");
}

async fn spawn_session_with_blocked_subagent_permission() -> (
    TempDir,
    TestHarness,
    String,
    Arc<std::sync::Mutex<Option<Arc<TeamHandle>>>>,
) {
    let dir = TempDir::new().expect("temp dir");
    let root_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "tc-spawn".to_owned(),
                name: "invoke_subagent".to_owned(),
                arguments: json!({
                    "prompt": "run shell command",
                    "background": true,
                    "name": "blocked-worker",
                }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("spawned"),
    ]));
    let child_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "child-bash-blocked".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({ "command": "echo never" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("unreachable"),
    ]));

    let team_slot = Arc::new(std::sync::Mutex::new(None));
    let team_slot_factory = Arc::clone(&team_slot);
    let default_cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.clone());
        let (session, team) = build_team_session(
            Arc::clone(&root_wire),
            Arc::clone(&child_wire),
            cwd,
            SessionMode::Manual,
            req.permission_handler,
            req.subagent_permission_handler,
        );
        *team_slot_factory.lock().expect("lock team slot") = Some(team);
        Ok(session)
    });

    let session_id = initialize_team_session(&mut harness, true).await;
    harness
        .send_prompt(3, &session_id, json!("spawn blocked worker"))
        .await
        .expect("send prompt");
    _ = wait_for_prompt_done_and_child_bash_perm(&mut harness, 3).await;

    (dir, harness, session_id, team_slot)
}

struct SpawnThenBlockWire {
    spawned: AtomicBool,
}

#[async_trait]
impl Wire for SpawnThenBlockWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        if self.spawned.swap(true, Ordering::SeqCst) {
            Ok(Box::pin(stream::pending()))
        } else {
            let events = vec![
                Ok(ResponseEvent::ToolCall {
                    id: "tc-spawn-block".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    arguments: json!({
                        "prompt": "run shell command",
                        "background": true,
                        "name": "cancel-worker",
                    }),
                    thought_signature: None,
                    wire: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }
}

fn build_team_session(
    root_wire: Arc<dyn Wire>,
    child_wire: Arc<dyn Wire>,
    cwd: PathBuf,
    mode: SessionMode,
    root_permission_handler: Arc<dyn PermissionHandler>,
    subagent_permission_handler: Arc<dyn PermissionHandler>,
) -> (AcpSession, Arc<TeamHandle>) {
    let mailbox = Arc::new(AgentMailbox::new());
    let (initial_steering_tx, _initial_steering_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, initial_steering_tx);
    let (team_event_tx, team_event_rx) = mpsc::unbounded_channel();

    let session_mode = Arc::new(RwLock::new(mode));
    let mut child_tools = ToolRegistry::new();
    child_tools.register(Arc::new(StubBashTool));
    let child_spawner = AgentSpawner::new(child_wire, Arc::new(child_tools), TEST_MODEL)
        .with_permission_handler(subagent_permission_handler)
        .with_session_mode_handle(Arc::clone(&session_mode));

    let team = Arc::new(
        TeamHandle::with_mailbox(child_spawner.clone(), Arc::clone(&mailbox))
            .with_event_sender(team_event_tx),
    );

    let mut root_tools = ToolRegistry::new();
    root_tools.register(Arc::new(InvokeSubagentTool::with_team(
        child_spawner,
        Arc::clone(&team),
    )));

    let agent: Agent = AgentTestBuilder::new(cwd)
        .wire(root_wire)
        .tools(root_tools)
        .session_mode(mode)
        .build()
        .with_session_mode_handle(session_mode)
        .with_permission_handler(root_permission_handler);

    let session = AcpSession::new(agent).with_team(Arc::clone(&team), team_event_rx);
    (session, team)
}
