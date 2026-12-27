use std::time::Duration;

use ox_jsonrpc::{
    Notification, ParsedFrame, REQUEST_CANCELLED, Request, Response, parse_frame, read_line,
    write_message,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HOST_METHOD_COMPLETE, HOST_METHOD_LOG,
    HOST_METHOD_NOTICE, HOST_METHOD_STANDING_STATE, HookEvent, HookInput, HookUsage,
    HostCompleteParams, HostCompleteResult, HostNoticeParams, HostStandingStateParams,
    PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode, PluginHookResult,
    PluginManifest, PluginNoticeSeverity, ToolCallParams, ToolCallResult, WireContentBlock,
    WireMessage, WireRole,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{BufReader, DuplexStream, duplex};

use crate::config::{CompletenessGateConfig, GoalConfig};
use crate::state::{GoalStatus, GoalStore};

use super::serve;

struct TestHarness {
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    next_id: u64,
    notices: Vec<HostNoticeParams>,
    standing_states: Vec<HostStandingStateParams>,
    logs: Vec<Value>,
}

impl TestHarness {
    fn spawn(config: GoalConfig) -> Self {
        let (client_tx, server_rx) = duplex(64 * 1024);
        let (server_tx, client_rx) = duplex(64 * 1024);
        let server = tokio::spawn(async move { serve(server_rx, server_tx, config).await });
        Self {
            writer: client_tx,
            reader: BufReader::new(client_rx),
            server,
            next_id: 1,
            notices: Vec::new(),
            standing_states: Vec::new(),
            logs: Vec::new(),
        }
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request::new(id, method, params);
        write_message(&mut self.writer, &req)
            .await
            .expect("write request");
        id
    }

    async fn send_cancel(&mut self, id: u64) {
        let notification = Notification::cancel_request(id);
        write_message(&mut self.writer, &notification)
            .await
            .expect("write cancel");
    }

    async fn call<T: serde::de::DeserializeOwned>(&mut self, method: &str, params: Value) -> T {
        let id = self.send_request(method, params).await;
        let resp = self.read_response_for(id, None).await;
        let val = resp.into_result().expect("RPC ok result");
        serde_json::from_value(val).expect("deserialize result")
    }

    async fn read_response_for(
        &mut self,
        expected_id: u64,
        mut on_complete: Option<
            &mut dyn FnMut(HostCompleteParams) -> Result<HostCompleteResult, String>,
        >,
    ) -> Response {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(5), read_line(&mut self.reader))
                .await
                .expect("timed out reading frame")
                .expect("read line")
                .expect("unexpected EOF");
            match parse_frame(&line).expect("parse frame") {
                ParsedFrame::Response(resp) => {
                    if resp.id == json!(expected_id) {
                        return resp;
                    }
                    panic!("unexpected response id: {:?}", resp.id);
                }
                ParsedFrame::Request(req) => {
                    if req.id.is_none() {
                        self.record_notification(&req);
                        continue;
                    }
                    let req_id = req.id.expect("request id");
                    if req.method == HOST_METHOD_COMPLETE {
                        let params: HostCompleteParams =
                            serde_json::from_value(req.params.unwrap_or(Value::Null))
                                .expect("decode host/complete params");
                        let handler = on_complete
                            .as_mut()
                            .expect("unexpected host/complete callback");
                        let resp = match handler(params) {
                            Ok(res) => Response::ok_serialize(req_id, &res),
                            Err(msg) => {
                                Response::err(req_id, ox_jsonrpc::RpcError::internal_error(msg))
                            }
                        };
                        write_message(&mut self.writer, &resp)
                            .await
                            .expect("write host/complete response");
                    } else {
                        panic!("unexpected host callback method: {}", req.method);
                    }
                }
            }
        }
    }

    fn record_notification(&mut self, req: &Request) {
        let params = req.params.clone().unwrap_or(Value::Null);
        match req.method.as_str() {
            HOST_METHOD_NOTICE => {
                let notice: HostNoticeParams =
                    serde_json::from_value(params).expect("decode host/notice");
                self.notices.push(notice);
            }
            HOST_METHOD_STANDING_STATE => {
                let state: HostStandingStateParams =
                    serde_json::from_value(params).expect("decode host/standing_state");
                self.standing_states.push(state);
            }
            HOST_METHOD_LOG => {
                self.logs.push(params);
            }
            other => panic!("unexpected notification `{other}`"),
        }
    }

    async fn shutdown(mut self) {
        let _: Value = self.call("shutdown", json!({})).await;
        drop(self.writer);
        self.server
            .await
            .expect("join server task")
            .expect("server exited cleanly");
    }
}

fn config_with_temp_store(dir: &TempDir) -> GoalConfig {
    GoalConfig {
        cooldown_secs: Some(0),
        max_backoff_secs: Some(0),
        verifier_model: Some("test-model".to_owned()),
        state_dir: Some(dir.path().to_path_buf()),
        ..GoalConfig::default()
    }
}

#[tokio::test]
async fn initialize_advertises_standing_hooks_deferred_tools_and_goal_command() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));

    let manifest: PluginManifest = harness.call("initialize", json!({})).await;
    assert_eq!(manifest.name, "ox-plugin-goal");
    assert!(manifest.capabilities.cancellation);
    assert!(manifest.capabilities.standing_hooks);
    assert_eq!(manifest.commands.len(), 1);
    assert_eq!(manifest.commands[0].name, "goal");
    assert_eq!(manifest.tools.len(), 3);
    assert!(manifest.tools.iter().all(|tool| tool.deferred));
    let events: Vec<HookEvent> = manifest.hooks.iter().map(|h| h.event).collect();
    assert_eq!(events, vec![HookEvent::TurnEnd, HookEvent::Stop]);

    let listed: CommandListResult = harness.call("command/list", json!({})).await;
    assert_eq!(listed.commands.len(), 1);
    assert_eq!(listed.commands[0].name, "goal");

    harness.shutdown().await;
}

#[tokio::test]
async fn goal_command_and_stop_loop_block_on_continue_and_terminate_on_verdicts() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let start: PluginCommandOutput = harness
        .call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: "Ship feature A --max-rounds 5".to_owned(),
                context: PluginCommandContext {
                    session_id: Some("session-loop".to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await;
    assert_eq!(start.mode, PluginCommandOutputMode::Prompt);
    assert_eq!(harness.notices.len(), 1);
    assert_eq!(harness.notices[0].severity, PluginNoticeSeverity::Accent);
    assert!(harness.notices[0].started_at_ms.is_some());
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    // Round 1: verifier returns `continue` -> Stop blocks with next_step.
    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp")
                    .with_session_id(Some("session-loop".to_owned()))
                    .with_last_assistant_message(Some("Wrote initial code.".to_owned())),
            )
            .expect("serialize stop"),
        )
        .await;
    let mut seen_model = None;
    let mut on_continue = |params: HostCompleteParams| {
        seen_model = params.model;
        Ok(HostCompleteResult {
            content: r#"{"verdict": "continue", "reason": "Tests not run.", "next_step": "Run cargo test."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let resp = harness
        .read_response_for(stop_id, Some(&mut on_continue))
        .await;
    let hook_res: PluginHookResult =
        serde_json::from_value(resp.into_result().expect("ok")).expect("decode hook result");
    assert!(hook_res.block);
    assert_eq!(hook_res.reason.as_deref(), Some("Run cargo test."));
    assert_eq!(seen_model.as_deref(), Some("test-model"));

    // Round 2: verifier returns `completed` -> Stop allows, clears notice, decrements standing state.
    let stop_id2 = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp")
                    .with_session_id(Some("session-loop".to_owned()))
                    .with_last_assistant_message(Some("All tests pass.".to_owned())),
            )
            .expect("serialize stop 2"),
        )
        .await;
    let mut on_completed = |_params: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: r#"{"verdict": "completed", "reason": "All checks pass."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let resp2 = harness
        .read_response_for(stop_id2, Some(&mut on_completed))
        .await;
    let hook_res2: PluginHookResult =
        serde_json::from_value(resp2.into_result().expect("ok")).expect("decode hook result 2");
    assert!(!hook_res2.block);
    assert!(
        hook_res2
            .system_message
            .as_deref()
            .is_some_and(|m| m.contains("completed"))
    );
    assert_eq!(
        harness.notices.last().and_then(|n| n.message.as_ref()),
        None
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    let store = GoalStore::new(dir.path().to_path_buf());
    let persisted = store.load("session-loop").expect("load").expect("state");
    assert_eq!(persisted.status, GoalStatus::Completed);
    assert_eq!(persisted.rounds_started, 1);

    harness.shutdown().await;
}

#[tokio::test]
async fn stop_loop_terminates_immediately_on_blocked_and_impossible() {
    for (verdict_str, expected_status) in [
        ("blocked", GoalStatus::Blocked),
        ("impossible", GoalStatus::Impossible),
    ] {
        let dir = TempDir::new().expect("tempdir");
        let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
        let _: PluginManifest = harness.call("initialize", json!({})).await;

        let _: PluginCommandOutput = harness
            .call(
                "command/invoke",
                serde_json::to_value(CommandInvokeParams {
                    name: "goal".to_owned(),
                    args: "Do task".to_owned(),
                    context: PluginCommandContext {
                        session_id: Some("session-term".to_owned()),
                        ..PluginCommandContext::default()
                    },
                    trusted: Some(true),
                })
                .expect("serialize"),
            )
            .await;

        let stop_id = harness
            .send_request(
                "hook/invoke",
                serde_json::to_value(
                    HookInput::stop("/tmp").with_session_id(Some("session-term".to_owned())),
                )
                .expect("serialize"),
            )
            .await;
        let payload = format!(r#"{{"verdict": "{verdict_str}", "reason": "Cannot proceed."}}"#);
        let mut handler = move |_params: HostCompleteParams| {
            Ok(HostCompleteResult {
                content: payload.clone(),
                stop_reason: Some("end_turn".to_owned()),
            })
        };
        let resp = harness.read_response_for(stop_id, Some(&mut handler)).await;
        let hook_res: PluginHookResult =
            serde_json::from_value(resp.into_result().expect("ok")).expect("decode");
        assert!(!hook_res.block);
        assert_eq!(
            harness.notices.last().and_then(|n| n.message.as_ref()),
            None
        );
        assert_eq!(
            harness.standing_states.last().map(|s| s.active_count),
            Some(0)
        );

        let store = GoalStore::new(dir.path().to_path_buf());
        assert_eq!(
            store
                .load("session-term")
                .expect("load")
                .expect("state")
                .status,
            expected_status
        );

        harness.shutdown().await;
    }
}

#[tokio::test]
async fn turn_end_accumulates_cost_and_enforces_budget_caps() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let _: PluginCommandOutput = harness
        .call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: "Budgeted goal --max-rounds 10 --max-cost 1.00".to_owned(),
                context: PluginCommandContext {
                    session_id: Some("session-cost".to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await;

    for cost in [0.40, 0.65] {
        let _: PluginHookResult = harness
            .call(
                "hook/invoke",
                serde_json::to_value(
                    HookInput::turn_end("/tmp", 1)
                        .with_session_id(Some("session-cost".to_owned()))
                        .with_usage(Some(HookUsage {
                            cost_usd: Some(cost),
                            ..HookUsage::default()
                        })),
                )
                .expect("serialize turn_end"),
            )
            .await;
    }

    // Cost is now $1.05 >= $1.00 -> Stop should terminate without calling host/complete.
    let hook_res: PluginHookResult = harness
        .call(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-cost".to_owned())),
            )
            .expect("serialize stop"),
        )
        .await;
    assert!(!hook_res.block);
    assert!(
        hook_res
            .system_message
            .as_deref()
            .is_some_and(|m| m.contains("cost budget reached"))
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    // Also verify max_rounds and max_duration_secs caps.
    let store = GoalStore::new(dir.path().to_path_buf());
    let mut round_capped = store.load("session-cost").expect("load").expect("state");
    round_capped.status = GoalStatus::Active;
    round_capped.max_cost_usd = None;
    round_capped.rounds_started = 10;
    round_capped.max_rounds = 10;
    store.save("session-cost", &round_capped).expect("save");

    let round_res: PluginHookResult = harness
        .call(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-cost".to_owned())),
            )
            .expect("serialize stop"),
        )
        .await;
    assert!(!round_res.block);
    assert!(
        round_res
            .system_message
            .as_deref()
            .is_some_and(|m| m.contains("round budget reached"))
    );

    let mut time_capped = store.load("session-cost").expect("load").expect("state");
    time_capped.status = GoalStatus::Active;
    time_capped.rounds_started = 0;
    time_capped.started_at_ms = 0;
    time_capped.max_duration_secs = 60;
    store.save("session-cost", &time_capped).expect("save");

    let time_res: PluginHookResult = harness
        .call(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-cost".to_owned())),
            )
            .expect("serialize stop"),
        )
        .await;
    assert!(!time_res.block);
    assert!(
        time_res
            .system_message
            .as_deref()
            .is_some_and(|m| m.contains("duration budget reached"))
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn completeness_gate_runs_when_no_goal_active_and_respects_stop_block_count() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.completeness_gate = Some(CompletenessGateConfig {
        enabled: Some(true),
        model: Some("test-model".to_owned()),
        max_stop_blocks: Some(2),
        ..CompletenessGateConfig::default()
    });
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp")
                    .with_session_id(Some("session-gate".to_owned()))
                    .with_prompt(Some("Implement feature and add tests".to_owned()))
                    .with_last_assistant_message(Some("Implemented feature.".to_owned()))
                    .with_recent_messages(vec![WireMessage {
                        role: WireRole::User,
                        content: vec![WireContentBlock::Text {
                            text: "Implement feature and add tests".to_owned(),
                        }],
                    }])
                    .with_stop_block_count(0),
            )
            .expect("serialize stop"),
        )
        .await;

    let mut captured_prompt = String::new();
    let mut on_gate = |params: HostCompleteParams| {
        captured_prompt = params.prompt;
        Ok(HostCompleteResult {
            content: r#"{"verdict": "continue", "reason": "Missing tests.", "next_step": "Add unit tests."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let resp = harness.read_response_for(stop_id, Some(&mut on_gate)).await;
    let res: PluginHookResult =
        serde_json::from_value(resp.into_result().expect("ok")).expect("decode");
    assert!(res.block);
    assert_eq!(res.reason.as_deref(), Some("Add unit tests."));
    assert!(captured_prompt.contains("Implement feature and add tests"));
    assert!(captured_prompt.contains("Implemented feature."));

    // When stop_block_count >= max_stop_blocks (2), allow without calling host/complete.
    let capped: PluginHookResult = harness
        .call(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp")
                    .with_session_id(Some("session-gate".to_owned()))
                    .with_stop_block_count(2),
            )
            .expect("serialize stop"),
        )
        .await;
    assert!(!capped.block);

    harness.shutdown().await;
}

#[tokio::test]
async fn cancel_request_aborts_cooldown_sleep_promptly() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.cooldown_secs = Some(30);
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let _: PluginCommandOutput = harness
        .call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: "Long cooldown goal".to_owned(),
                context: PluginCommandContext {
                    session_id: Some("session-cancel".to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await;

    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-cancel".to_owned())),
            )
            .expect("serialize"),
        )
        .await;

    tokio::time::sleep(Duration::from_millis(20)).await;
    harness.send_cancel(stop_id).await;

    let resp = harness.read_response_for(stop_id, None).await;
    let err = resp.error.expect("expected cancellation error");
    assert_eq!(err.code, REQUEST_CANCELLED);

    harness.shutdown().await;
}

#[tokio::test]
async fn deferred_goal_tools_update_and_deactivate_standing_state() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let _: PluginCommandOutput = harness
        .call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: "Refactor module".to_owned(),
                context: PluginCommandContext {
                    session_id: Some("session-tools".to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await;
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    let update: ToolCallResult = harness
        .call(
            "tool/call",
            serde_json::to_value(ToolCallParams {
                name: "goal_update".to_owned(),
                arguments: json!({ "note": "Extracted helper module" }),
                cwd: None,
                trusted: None,
                session_id: Some("session-tools".to_owned()),
                agent_id: None,
            })
            .expect("serialize"),
        )
        .await;
    assert!(!update.is_error);

    let status: ToolCallResult = harness
        .call(
            "tool/call",
            serde_json::to_value(ToolCallParams {
                name: "goal_status".to_owned(),
                arguments: json!({}),
                cwd: None,
                trusted: None,
                session_id: Some("session-tools".to_owned()),
                agent_id: None,
            })
            .expect("serialize"),
        )
        .await;
    assert!(status.content.contains("Extracted helper module"));

    let report: ToolCallResult = harness
        .call(
            "tool/call",
            serde_json::to_value(ToolCallParams {
                name: "goal_report".to_owned(),
                arguments: json!({ "status": "completed", "summary": "Refactor verified" }),
                cwd: None,
                trusted: None,
                session_id: Some("session-tools".to_owned()),
                agent_id: None,
            })
            .expect("serialize"),
        )
        .await;
    assert!(!report.is_error);
    assert_eq!(
        harness.notices.last().and_then(|n| n.message.as_ref()),
        None
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn verifier_malformed_verdict_fails_safe_and_increments_consecutive_errors() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let _: PluginCommandOutput = harness
        .call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: "Handle verifier error".to_owned(),
                context: PluginCommandContext {
                    session_id: Some("session-err".to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await;

    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-err".to_owned())),
            )
            .expect("serialize"),
        )
        .await;
    let mut on_bad = |_params: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: "not valid json at all".to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let resp = harness.read_response_for(stop_id, Some(&mut on_bad)).await;
    let hook_res: PluginHookResult =
        serde_json::from_value(resp.into_result().expect("ok")).expect("decode");
    assert!(!hook_res.block);
    assert_eq!(harness.logs.len(), 1);

    let store = GoalStore::new(dir.path().to_path_buf());
    let persisted = store.load("session-err").expect("load").expect("state");
    assert_eq!(persisted.status, GoalStatus::Active);
    assert_eq!(persisted.consecutive_errors, 1);

    harness.shutdown().await;
}
