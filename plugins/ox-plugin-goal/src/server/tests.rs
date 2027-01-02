use std::time::Duration;

use ox_jsonrpc::{
    INVALID_PARAMS, Notification, ParsedFrame, REQUEST_CANCELLED, Request, Response, RpcError,
    parse_frame, read_line, write_message,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, EnqueueDelivery, HOST_METHOD_COMPLETE,
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_STANDING_STATE,
    HookEvent, HookInput, HookUsage, HostCompleteParams, HostCompleteResult,
    HostEnqueuePromptParams, HostEnqueuePromptResult, HostNoticeParams, HostStandingStateParams,
    PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode, PluginHookResult,
    PluginManifest, PluginNoticeSeverity, SESSION_END_REASON_CLOSE, ToolCallParams, ToolCallResult,
    WireContentBlock, WireMessage, WireRole,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{BufReader, DuplexStream, duplex};

use super::{GoalServerOptions, MAX_CONSECUTIVE_VERIFIER_ERRORS, serve};
use crate::config::{CompletenessGateConfig, GoalConfig};
use crate::state::{GoalBudgetOverrides, GoalState, GoalStatus, GoalStore, now_epoch_ms};

struct TestHarness {
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    next_id: u64,
    notices: Vec<HostNoticeParams>,
    standing_states: Vec<HostStandingStateParams>,
    logs: Vec<Value>,
    enqueued: Vec<HostEnqueuePromptParams>,
    enqueue_outcome: Result<HostEnqueuePromptResult, String>,
}

impl TestHarness {
    fn from_parts(
        writer: DuplexStream,
        reader: DuplexStream,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> Self {
        Self {
            writer,
            reader: BufReader::new(reader),
            server,
            next_id: 1,
            notices: Vec::new(),
            standing_states: Vec::new(),
            logs: Vec::new(),
            enqueued: Vec::new(),
            enqueue_outcome: Ok(HostEnqueuePromptResult {
                accepted: true,
                delivery: EnqueueDelivery::StartedTurn,
            }),
        }
    }

    fn spawn(config: GoalConfig) -> Self {
        Self::spawn_with_overlays(config, Vec::new())
    }

    fn spawn_serve(config: GoalConfig) -> Self {
        let (client_tx, server_rx) = duplex(64 * 1024);
        let (server_tx, client_rx) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            serve(server_rx, server_tx, GoalServerOptions::new(config)).await
        });
        Self::from_parts(client_tx, client_rx, server)
    }

    fn spawn_with_overlays(base: GoalConfig, overlays: Vec<GoalConfig>) -> Self {
        let (client_tx, server_rx) = duplex(64 * 1024);
        let (server_tx, client_rx) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            serve(
                server_rx,
                server_tx,
                GoalServerOptions::new(base).with_overlays(overlays),
            )
            .await
        });
        Self::from_parts(client_tx, client_rx, server)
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

    async fn invoke_goal(&mut self, session_id: &str, args: &str) -> PluginCommandOutput {
        self.call(
            "command/invoke",
            serde_json::to_value(CommandInvokeParams {
                name: "goal".to_owned(),
                args: args.to_owned(),
                context: PluginCommandContext {
                    session_id: Some(session_id.to_owned()),
                    ..PluginCommandContext::default()
                },
                trusted: Some(true),
            })
            .expect("serialize"),
        )
        .await
    }

    async fn invoke_session_end(
        &mut self,
        session_id: &str,
        reason: Option<&str>,
        is_subagent: Option<bool>,
    ) -> PluginHookResult {
        let mut input = HookInput::session_end("/tmp")
            .with_session_id(Some(session_id.to_owned()))
            .with_reason(reason.map(str::to_owned));
        if let Some(subagent) = is_subagent {
            input = input.with_is_subagent(subagent);
        }
        self.call(
            "hook/invoke",
            serde_json::to_value(input).expect("serialize"),
        )
        .await
    }

    async fn invoke_stop_with(
        &mut self,
        input: HookInput,
        on_complete: Option<
            &mut dyn FnMut(HostCompleteParams) -> Result<HostCompleteResult, String>,
        >,
    ) -> PluginHookResult {
        let id = self
            .send_request(
                "hook/invoke",
                serde_json::to_value(input).expect("serialize"),
            )
            .await;
        let resp = self.read_response_for(id, on_complete).await;
        serde_json::from_value(resp.into_result().expect("ok")).expect("decode hook result")
    }

    async fn read_response_for(
        &mut self,
        expected_id: u64,
        mut on_complete: Option<
            &mut dyn FnMut(HostCompleteParams) -> Result<HostCompleteResult, String>,
        >,
    ) -> Response {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), read_line(&mut self.reader))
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
                    match req.method.as_str() {
                        HOST_METHOD_COMPLETE => {
                            let params: HostCompleteParams =
                                serde_json::from_value(req.params.unwrap_or(Value::Null))
                                    .expect("decode host/complete params");
                            let handler = on_complete
                                .as_mut()
                                .expect("unexpected host/complete callback");
                            let resp = match handler(params) {
                                Ok(res) => Response::ok_serialize(req_id, &res),
                                Err(msg) => Response::err(req_id, RpcError::internal_error(msg)),
                            };
                            write_message(&mut self.writer, &resp)
                                .await
                                .expect("write host/complete response");
                        }
                        HOST_METHOD_ENQUEUE_PROMPT => {
                            let params: HostEnqueuePromptParams =
                                serde_json::from_value(req.params.unwrap_or(Value::Null))
                                    .expect("decode host/enqueue_prompt params");
                            self.enqueued.push(params);
                            let resp = match &self.enqueue_outcome {
                                Ok(res) => Response::ok_serialize(req_id, res),
                                Err(msg) => {
                                    Response::err(req_id, RpcError::internal_error(msg.clone()))
                                }
                            };
                            write_message(&mut self.writer, &resp)
                                .await
                                .expect("write host/enqueue_prompt response");
                        }
                        other => panic!("unexpected host callback method: {other}"),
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
    let mut harness = TestHarness::spawn_serve(config_with_temp_store(&dir));

    let manifest: PluginManifest = harness.call("initialize", json!({})).await;
    assert_eq!(manifest.name, "ox-plugin-goal");
    assert!(manifest.capabilities.cancellation);
    assert!(manifest.capabilities.standing_hooks);
    assert_eq!(manifest.commands.len(), 1);
    assert_eq!(manifest.commands[0].name, "goal");
    assert_eq!(manifest.tools.len(), 3);
    assert!(manifest.tools.iter().all(|tool| tool.deferred));
    let events: Vec<HookEvent> = manifest.hooks.iter().map(|h| h.event).collect();
    assert_eq!(
        events,
        vec![HookEvent::TurnEnd, HookEvent::Stop, HookEvent::SessionEnd]
    );

    let listed: CommandListResult = harness.call("command/list", json!({})).await;
    assert_eq!(listed.commands.len(), 1);
    assert_eq!(listed.commands[0].name, "goal");

    harness.shutdown().await;
}

#[tokio::test]
async fn initialize_does_not_emit_disk_standing_state_and_enforces_overlay_and_validation() {
    let trusted_dir = TempDir::new().expect("trusted dir");
    let untrusted_dir = TempDir::new().expect("untrusted dir");
    let store = GoalStore::new(trusted_dir.path().to_path_buf());
    let preexisting = GoalState::new(
        "Persisted goal".to_owned(),
        &GoalConfig::default(),
        GoalBudgetOverrides::default(),
        1_700_000_000_000,
    );
    store
        .save("session-persisted", &preexisting)
        .expect("save preexisting");

    let base = GoalConfig {
        max_rounds: Some(15),
        max_cost_usd: Some(5.0),
        cooldown_secs: Some(0),
        max_backoff_secs: Some(0),
        state_dir: Some(trusted_dir.path().to_path_buf()),
        ..GoalConfig::default()
    };
    let overlay = GoalConfig {
        max_rounds: Some(100),
        max_cost_usd: Some(2.0),
        verifier_model: Some("test-model".to_owned()),
        state_dir: Some(untrusted_dir.path().to_path_buf()),
        ..GoalConfig::default()
    };

    let mut harness = TestHarness::spawn_with_overlays(base, vec![overlay]);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    assert_eq!(
        harness.standing_states,
        Vec::<HostStandingStateParams>::new(),
        "initialize must not emit standing_state > 0 from persisted disk files"
    );
    assert_eq!(
        store
            .load("session-persisted")
            .expect("load persisted")
            .expect("persisted goal")
            .status,
        GoalStatus::Active
    );

    let invalid_id = harness
        .send_request(
            "initialize",
            json!({
                "config": {
                    "verifier_model": "test-model",
                    "verifier_profile": "fast"
                }
            }),
        )
        .await;
    let invalid_resp = harness.read_response_for(invalid_id, None).await;
    let err = invalid_resp.error.expect("invalid config error");
    assert_eq!(err.code, INVALID_PARAMS);

    _ = harness
        .invoke_goal("session-clamped", "Clamped budget")
        .await;
    let saved = store
        .load("session-clamped")
        .expect("load from trusted dir")
        .expect("state saved in trusted dir, not overlay state_dir");
    assert_eq!(saved.max_rounds, Some(15));
    assert_eq!(saved.max_cost_usd, Some(2.0));
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    let _: PluginManifest = harness.call("initialize", json!({})).await;
    let cleared_notice = harness.notices.last().expect("cleared notice on re-init");
    assert_eq!(cleared_notice.key, "goal:session-clamped");
    assert_eq!(cleared_notice.message, None);
    assert_eq!(cleared_notice.started_at_ms, None);
    assert_eq!(
        cleared_notice.session_id.as_deref(),
        Some("session-clamped")
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0),
        "re-initialize must clear previously active standing_state to 0"
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn goal_command_and_stop_loop_enqueue_on_continue_and_terminate_on_verdicts() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    let start = harness
        .invoke_goal("session-loop", "Ship feature A --max-rounds 5")
        .await;
    assert_eq!(start.mode, PluginCommandOutputMode::Prompt);
    assert_eq!(harness.notices.len(), 1);
    assert_eq!(harness.notices[0].key, "goal:session-loop");
    assert_eq!(
        harness.notices[0].message.as_deref(),
        Some("Goal active (0/5)")
    );
    assert_eq!(harness.notices[0].severity, PluginNoticeSeverity::Accent);
    assert!(harness.notices[0].started_at_ms.is_some());
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    let mut captured_params = None;
    let mut on_continue = |params: HostCompleteParams| {
        captured_params = Some(params);
        Ok(HostCompleteResult {
            content: r#"{"verdict": "continue", "reason": "Tests not run.", "next_step": "Run cargo test."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let hook_res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp")
                .with_session_id(Some("session-loop".to_owned()))
                .with_last_assistant_message(Some("Wrote initial code.".to_owned())),
            Some(&mut on_continue),
        )
        .await;
    assert!(!hook_res.block);
    assert_eq!(hook_res.reason, None);
    assert_eq!(
        harness.enqueued,
        vec![HostEnqueuePromptParams {
            prompt: "Run cargo test.".to_owned(),
            session_id: Some("session-loop".to_owned()),
            source: Some("goal:session-loop".to_owned()),
            wake_if_idle: true,
            steer_if_busy: false,
        }]
    );
    let sent = captured_params.expect("host/complete params");
    assert_eq!(sent.model.as_deref(), Some("test-model"));
    assert_eq!(sent.session_id.as_deref(), Some("session-loop"));
    assert!(sent.prompt.contains("Ship feature A"));
    assert!(sent.prompt.contains("Wrote initial code."));
    assert!(
        sent.system
            .as_deref()
            .is_some_and(|s| s.contains("verdict"))
    );
    assert_eq!(
        harness.notices.last().and_then(|n| n.message.as_deref()),
        Some("Goal active (1/5)")
    );

    let mut on_completed = |_params: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: r#"{"verdict": "completed", "reason": "All checks pass."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let hook_res2 = harness
        .invoke_stop_with(
            HookInput::stop("/tmp")
                .with_session_id(Some("session-loop".to_owned()))
                .with_last_assistant_message(Some("All tests pass.".to_owned())),
            Some(&mut on_completed),
        )
        .await;
    assert!(!hook_res2.block);
    assert!(
        hook_res2
            .system_message
            .as_deref()
            .is_some_and(|m| m.contains("completed"))
    );
    assert_eq!(
        harness.notices.last().map(|n| n.key.as_str()),
        Some("goal:session-loop")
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
    assert!(persisted.ended_at_ms.is_some());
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
        _ = harness.invoke_goal("session-term", "Do task").await;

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
async fn multi_session_standing_state_and_per_session_notices_stay_isolated() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    _ = harness.invoke_goal("session-a", "Goal A").await;
    _ = harness.invoke_goal("session-b", "Goal B").await;
    _ = harness.invoke_goal("session-a", "pause").await;
    _ = harness.invoke_goal("session-b", "clear").await;

    let counts: Vec<usize> = harness
        .standing_states
        .iter()
        .map(|s| s.active_count)
        .collect();
    assert_eq!(counts, vec![1, 2, 1, 0]);
    assert_eq!(harness.notices[0].key, "goal:session-a");
    assert_eq!(harness.notices[1].key, "goal:session-b");
    assert_eq!(harness.notices[2].key, "goal:session-a");
    assert_eq!(harness.notices[2].message, None);
    assert_eq!(harness.notices[3].key, "goal:session-b");
    assert_eq!(harness.notices[3].message, None);

    let paused_stop: PluginHookResult = harness
        .call(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-a".to_owned())),
            )
            .expect("serialize"),
        )
        .await;
    assert!(!paused_stop.block);

    harness.shutdown().await;
}

#[tokio::test]
async fn turn_end_accumulates_cost_and_enforces_budget_caps() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal(
            "session-cost",
            "Budgeted goal --max-rounds 10 --max-cost 1.00",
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

    let store = GoalStore::new(dir.path().to_path_buf());
    assert_budget_cap(&mut harness, &store, "session-cost", "cost budget reached").await;

    let mut round_capped = store.load("session-cost").expect("load").expect("state");
    round_capped.status = GoalStatus::Active;
    round_capped.ended_at_ms = None;
    round_capped.max_cost_usd = None;
    round_capped.rounds_started = 10;
    round_capped.max_rounds = Some(10);
    store.save("session-cost", &round_capped).expect("save");
    assert_budget_cap(&mut harness, &store, "session-cost", "round budget reached").await;

    let mut time_capped = store.load("session-cost").expect("load").expect("state");
    time_capped.status = GoalStatus::Active;
    time_capped.ended_at_ms = None;
    time_capped.rounds_started = 0;
    time_capped.started_at_ms = 0;
    time_capped.max_duration_secs = Some(60);
    store.save("session-cost", &time_capped).expect("save");
    assert_budget_cap(
        &mut harness,
        &store,
        "session-cost",
        "duration budget reached",
    )
    .await;

    let mut uncapped = store.load("session-cost").expect("load").expect("state");
    uncapped.status = GoalStatus::Active;
    uncapped.ended_at_ms = None;
    uncapped.rounds_started = 100;
    uncapped.started_at_ms = 0;
    uncapped.max_rounds = None;
    uncapped.max_duration_secs = None;
    uncapped.max_cost_usd = None;
    store.save("session-cost", &uncapped).expect("save");
    let mut on_continue = |_: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: r#"{"verdict":"continue","reason":"more work","next_step":"keep going"}"#
                .to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-cost".to_owned())),
            Some(&mut on_continue),
        )
        .await;
    assert!(!res.block);
    assert_eq!(res.reason, None);
    assert_eq!(
        harness.enqueued.last().map(|p| p.prompt.as_str()),
        Some("keep going")
    );
    let notice = harness.notices.last().expect("uncapped goal notice");
    assert_eq!(notice.message.as_deref(), Some("Goal active (round 101)"));

    harness.shutdown().await;
}

async fn assert_budget_cap(
    harness: &mut TestHarness,
    store: &GoalStore,
    session_id: &str,
    expected_msg: &str,
) {
    let res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some(session_id.to_owned())),
            None,
        )
        .await;
    assert!(!res.block);
    assert!(
        res.system_message
            .as_deref()
            .is_some_and(|m| m.contains(expected_msg))
    );
    assert_eq!(
        harness.notices.last().and_then(|n| n.message.as_ref()),
        None
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );
    let persisted = store.load(session_id).expect("load").expect("state");
    assert_eq!(persisted.status, GoalStatus::Blocked);
    assert!(persisted.ended_at_ms.is_some());
}

#[tokio::test]
async fn completeness_gate_runs_when_no_goal_active_and_handles_all_outcomes() {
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

    let mut captured_prompt = String::new();
    let mut on_continue = |params: HostCompleteParams| {
        captured_prompt = params.prompt;
        Ok(HostCompleteResult {
            content: r#"{"verdict": "continue", "reason": "Missing tests.", "next_step": "Add unit tests."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let res = harness
        .invoke_stop_with(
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
            Some(&mut on_continue),
        )
        .await;
    assert!(res.block);
    assert_eq!(res.reason.as_deref(), Some("Add unit tests."));
    assert!(captured_prompt.contains("Implement feature and add tests"));
    assert!(captured_prompt.contains("Implemented feature."));

    let mut on_done = |_params: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: r#"{"verdict": "completed", "reason": "Fulfilled."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let done_res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-gate".to_owned())),
            Some(&mut on_done),
        )
        .await;
    assert!(!done_res.block);

    let mut on_rpc_err = |_params: HostCompleteParams| Err("upstream unavailable".to_owned());
    let err_res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-gate".to_owned())),
            Some(&mut on_rpc_err),
        )
        .await;
    assert!(!err_res.block);
    assert_eq!(harness.logs.len(), 1);

    let capped = harness
        .invoke_stop_with(
            HookInput::stop("/tmp")
                .with_session_id(Some("session-gate".to_owned()))
                .with_stop_block_count(2),
            None,
        )
        .await;
    assert!(!capped.block);

    _ = harness
        .invoke_goal("session-gate", "Active goal overrides gate")
        .await;
    let mut saw_goal_prompt = false;
    let mut on_goal = |params: HostCompleteParams| {
        saw_goal_prompt = params.prompt.contains("<goal>");
        Ok(HostCompleteResult {
            content: r#"{"verdict": "completed", "reason": "Done."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    _ = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-gate".to_owned())),
            Some(&mut on_goal),
        )
        .await;
    assert!(saw_goal_prompt);

    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_request_aborts_cooldown_sleep_promptly() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.cooldown_secs = Some(30);
    cfg.max_backoff_secs = Some(60);
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-cancel", "Long cooldown goal")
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

    tokio::task::yield_now().await;
    harness.send_cancel(stop_id).await;

    let resp = harness.read_response_for(stop_id, None).await;
    let err = resp.error.expect("expected cancellation error");
    assert_eq!(err.code, REQUEST_CANCELLED);
    assert!(err.message.contains("cooldown"));

    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn concurrent_pause_during_cooldown_prevents_stale_overwrite() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.cooldown_secs = Some(10);
    cfg.max_backoff_secs = Some(60);
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-race", "Concurrent pause test")
        .await;

    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-race".to_owned())),
            )
            .expect("serialize"),
        )
        .await;

    tokio::task::yield_now().await;
    _ = harness.invoke_goal("session-race", "pause").await;

    tokio::time::advance(Duration::from_secs(11)).await;
    let resp = harness.read_response_for(stop_id, None).await;
    let hook_res: PluginHookResult =
        serde_json::from_value(resp.into_result().expect("ok")).expect("decode");
    assert!(!hook_res.block);

    let store = GoalStore::new(dir.path().to_path_buf());
    assert_eq!(
        store
            .load("session-race")
            .expect("load")
            .expect("state")
            .status,
        GoalStatus::Paused
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn deferred_goal_tools_update_and_deactivate_standing_state() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-tools", "Refactor module")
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
    let last_notice = harness.notices.last().expect("deactivation notice");
    assert_eq!(last_notice.message, None);
    assert_eq!(last_notice.session_id.as_deref(), Some("session-tools"));
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    let persisted = GoalStore::new(dir.path().to_path_buf())
        .load("session-tools")
        .expect("load persisted goal")
        .expect("goal present");
    assert_eq!(persisted.status, GoalStatus::Completed);
    assert_eq!(
        persisted.last_verdict_reason.as_deref(),
        Some("Refactor verified")
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn continue_enqueue_failure_deactivates_goal_without_stale_standing_state() {
    for (label, outcome) in [
        (
            "rejected",
            Ok(HostEnqueuePromptResult {
                accepted: false,
                delivery: EnqueueDelivery::SessionNotFound,
            }),
        ),
        ("rpc-error", Err("enqueue unsupported".to_owned())),
    ] {
        let dir = TempDir::new().expect("tempdir");
        let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
        harness.enqueue_outcome = outcome;
        let _: PluginManifest = harness.call("initialize", json!({})).await;
        _ = harness.invoke_goal("session-enq-fail", "Run loop").await;

        let mut on_continue = |_params: HostCompleteParams| {
            Ok(HostCompleteResult {
                content:
                    r#"{"verdict": "continue", "reason": "More work.", "next_step": "Keep going."}"#
                        .to_owned(),
                stop_reason: Some("end_turn".to_owned()),
            })
        };
        let res = harness
            .invoke_stop_with(
                HookInput::stop("/tmp").with_session_id(Some("session-enq-fail".to_owned())),
                Some(&mut on_continue),
            )
            .await;
        assert!(!res.block, "case={label}");
        let msg = &res.system_message;
        assert!(
            msg.as_deref().is_some_and(|m| m.contains("Goal stopped")),
            "case={label}, msg={msg:?}"
        );
        assert_eq!(
            harness.notices.last().and_then(|n| n.message.as_ref()),
            None,
            "case={label}"
        );
        assert_eq!(
            harness.standing_states.last().map(|s| s.active_count),
            Some(0),
            "case={label}"
        );

        let store = GoalStore::new(dir.path().to_path_buf());
        let persisted = store
            .load("session-enq-fail")
            .expect("load")
            .expect("state");
        assert_eq!(persisted.status, GoalStatus::Blocked, "case={label}");
        assert!(persisted.ended_at_ms.is_some(), "case={label}");
        assert_eq!(persisted.rounds_started, 0, "case={label}");

        harness.shutdown().await;
    }
}

#[tokio::test]
async fn cancel_request_during_enqueue_prompt_preserves_active_goal_state() {
    let dir = TempDir::new().expect("tempdir");
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-enq-cancel", "Keep going after cancel")
        .await;

    let stop_id = harness
        .send_request(
            "hook/invoke",
            serde_json::to_value(
                HookInput::stop("/tmp").with_session_id(Some("session-enq-cancel".to_owned())),
            )
            .expect("serialize"),
        )
        .await;

    let mut saw_outbound_cancel = false;
    let stop_resp = loop {
        let line = tokio::time::timeout(Duration::from_secs(5), read_line(&mut harness.reader))
            .await
            .expect("timed out reading frame")
            .expect("read line")
            .expect("unexpected EOF");
        match parse_frame(&line).expect("parse frame") {
            ParsedFrame::Response(resp) => {
                assert_eq!(resp.id, json!(stop_id));
                break resp;
            }
            ParsedFrame::Request(req) if req.id.is_none() => {
                if req.method == "$/cancelRequest" {
                    saw_outbound_cancel = true;
                } else {
                    harness.record_notification(&req);
                }
            }
            ParsedFrame::Request(req) => {
                let req_id = req.id.expect("request id");
                match req.method.as_str() {
                    HOST_METHOD_COMPLETE => {
                        let reply = Response::ok_serialize(
                            req_id,
                            &HostCompleteResult {
                                content: r#"{"verdict": "continue", "reason": "More work.", "next_step": "Next step."}"#
                                    .to_owned(),
                                stop_reason: Some("end_turn".to_owned()),
                            },
                        );
                        write_message(&mut harness.writer, &reply)
                            .await
                            .expect("write host/complete response");
                    }
                    HOST_METHOD_ENQUEUE_PROMPT => {
                        harness.send_cancel(stop_id).await;
                    }
                    other => panic!("unexpected host callback method: {other}"),
                }
            }
        }
    };

    assert!(saw_outbound_cancel);
    let err = stop_resp.error.expect("expected cancellation error");
    assert_eq!(err.code, REQUEST_CANCELLED);

    let store = GoalStore::new(dir.path().to_path_buf());
    let persisted = store
        .load("session-enq-cancel")
        .expect("load")
        .expect("state");
    assert_eq!(persisted.status, GoalStatus::Active);
    assert_eq!(persisted.rounds_started, 0);
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn verifier_errors_retry_with_backoff_and_reset_on_recovery() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.cooldown_secs = Some(2);
    cfg.max_backoff_secs = Some(60);
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-retry", "Recover from transient verifier errors")
        .await;

    let started = tokio::time::Instant::now();
    let mut attempts = 0_u32;
    let mut on_complete = |_params: HostCompleteParams| {
        attempts += 1;
        match attempts {
            1 => Ok(HostCompleteResult {
                content: "not valid json at all".to_owned(),
                stop_reason: Some("end_turn".to_owned()),
            }),
            2 => Err("transient upstream timeout".to_owned()),
            _ => Ok(HostCompleteResult {
                content:
                    r#"{"verdict": "continue", "reason": "Recovered.", "next_step": "Keep going."}"#
                        .to_owned(),
                stop_reason: Some("end_turn".to_owned()),
            }),
        }
    };

    let res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-retry".to_owned())),
            Some(&mut on_complete),
        )
        .await;
    let elapsed = started.elapsed();

    assert_eq!(attempts, 3);
    // Initial cooldown (2s) + error #1 backoff (2s) + error #2 backoff (4s) = 8s.
    assert_eq!(elapsed, Duration::from_secs(8));
    assert!(!res.block);
    assert_eq!(res.reason, None);
    assert_eq!(harness.enqueued.len(), 1);
    assert_eq!(harness.enqueued[0].prompt, "Keep going.");
    assert_eq!(harness.logs.len(), 2);

    let store = GoalStore::new(dir.path().to_path_buf());
    let persisted = store.load("session-retry").expect("load").expect("state");
    assert_eq!(persisted.status, GoalStatus::Active);
    assert_eq!(persisted.consecutive_errors, 0);
    assert_eq!(persisted.rounds_started, 1);

    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn verifier_errors_block_at_cap_within_single_stop() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config_with_temp_store(&dir);
    cfg.cooldown_secs = Some(1);
    cfg.max_backoff_secs = Some(60);
    let mut harness = TestHarness::spawn(cfg);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-err", "Handle verifier errors")
        .await;

    let started = tokio::time::Instant::now();
    let mut attempts = 0_u32;
    let mut on_fail = |_params: HostCompleteParams| {
        attempts += 1;
        Err("timeout".to_owned())
    };
    let res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp").with_session_id(Some("session-err".to_owned())),
            Some(&mut on_fail),
        )
        .await;
    let elapsed = started.elapsed();

    assert_eq!(attempts, MAX_CONSECUTIVE_VERIFIER_ERRORS);
    // Delays: initial 1s + error #1 (1s) + error #2 (2s) + error #3 (4s) + error #4 (8s) = 16s.
    assert_eq!(elapsed, Duration::from_secs(16));
    assert!(!res.block);
    assert!(
        res.system_message
            .as_deref()
            .is_some_and(|m| m.contains("Goal blocked after"))
    );
    assert_eq!(harness.enqueued, Vec::<HostEnqueuePromptParams>::new());

    let store = GoalStore::new(dir.path().to_path_buf());
    let capped = store.load("session-err").expect("load").expect("state");
    assert_eq!(capped.status, GoalStatus::Blocked);
    assert!(capped.ended_at_ms.is_some());
    assert_eq!(capped.consecutive_errors, MAX_CONSECUTIVE_VERIFIER_ERRORS);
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
async fn session_end_only_pauses_root_session_close_and_preserves_other_sessions() {
    let dir = TempDir::new().expect("tempdir");
    let store = GoalStore::new(dir.path().to_path_buf());
    let mut harness = TestHarness::spawn(config_with_temp_store(&dir));
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    _ = harness.invoke_goal("session-end-a", "Finish task A").await;
    _ = harness.invoke_goal("session-end-b", "Finish task B").await;
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(2)
    );

    let notices_before = harness.notices.len();
    let standing_before = harness.standing_states.len();
    for (reason, is_subagent) in [
        (None, Some(false)),
        (None, None),
        (Some(SESSION_END_REASON_CLOSE), Some(true)),
        (None, Some(true)),
    ] {
        let res = harness
            .invoke_session_end("session-end-a", reason, is_subagent)
            .await;
        assert!(!res.block);
    }
    assert_eq!(harness.notices.len(), notices_before);
    assert_eq!(harness.standing_states.len(), standing_before);
    assert_eq!(
        store
            .load("session-end-a")
            .expect("load")
            .expect("state")
            .status,
        GoalStatus::Active
    );

    let close_res = harness
        .invoke_session_end("session-end-a", Some(SESSION_END_REASON_CLOSE), Some(false))
        .await;
    assert!(!close_res.block);
    assert_eq!(
        store
            .load("session-end-a")
            .expect("load a")
            .expect("state a")
            .status,
        GoalStatus::Paused
    );
    assert_eq!(
        store
            .load("session-end-b")
            .expect("load b")
            .expect("state b")
            .status,
        GoalStatus::Active
    );
    let last_notice = harness.notices.last().expect("cleared notice");
    assert_eq!(last_notice.key, "goal:session-end-a");
    assert_eq!(last_notice.message, None);
    assert_eq!(last_notice.session_id.as_deref(), Some("session-end-a"));
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );

    let notices_after_pause = harness.notices.len();
    let standing_after_pause = harness.standing_states.len();
    _ = harness
        .invoke_session_end("session-end-a", Some(SESSION_END_REASON_CLOSE), Some(false))
        .await;
    assert_eq!(harness.notices.len(), notices_after_pause);
    assert_eq!(harness.standing_states.len(), standing_after_pause);

    _ = harness
        .invoke_session_end("session-end-b", Some(SESSION_END_REASON_CLOSE), Some(false))
        .await;
    assert_eq!(
        store
            .load("session-end-b")
            .expect("load b")
            .expect("state b")
            .status,
        GoalStatus::Paused
    );
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn session_end_handles_terminal_untracked_and_disk_missing_sessions() {
    let dir = TempDir::new().expect("tempdir");
    let store = GoalStore::new(dir.path().to_path_buf());
    let config = config_with_temp_store(&dir);

    for (sid, terminal) in [
        ("session-completed", GoalStatus::Completed),
        ("session-blocked", GoalStatus::Blocked),
        ("session-impossible", GoalStatus::Impossible),
    ] {
        let mut state = GoalState::new(
            format!("Terminal {terminal}"),
            &config,
            GoalBudgetOverrides::default(),
            now_epoch_ms(),
        );
        state.status = terminal;
        store.save(sid, &state).expect("save terminal");
    }

    let untracked = GoalState::new(
        "Untracked after restart".to_owned(),
        &config,
        GoalBudgetOverrides::default(),
        now_epoch_ms(),
    );
    store
        .save("session-untracked", &untracked)
        .expect("save untracked");

    let mut harness = TestHarness::spawn(config);
    let _: PluginManifest = harness.call("initialize", json!({})).await;

    for (sid, terminal) in [
        ("session-completed", GoalStatus::Completed),
        ("session-blocked", GoalStatus::Blocked),
        ("session-impossible", GoalStatus::Impossible),
    ] {
        _ = harness
            .invoke_session_end(sid, Some(SESSION_END_REASON_CLOSE), Some(false))
            .await;
        assert_eq!(
            store.load(sid).expect("load").expect("state").status,
            terminal
        );
    }
    assert_eq!(harness.notices, Vec::<HostNoticeParams>::new());
    assert_eq!(
        harness.standing_states,
        Vec::<HostStandingStateParams>::new()
    );

    _ = harness
        .invoke_session_end(
            "session-untracked",
            Some(SESSION_END_REASON_CLOSE),
            Some(false),
        )
        .await;
    assert_eq!(
        store
            .load("session-untracked")
            .expect("load untracked")
            .expect("state")
            .status,
        GoalStatus::Paused
    );
    let untracked_notice = harness.notices.last().expect("untracked clear notice");
    assert_eq!(untracked_notice.key, "goal:session-untracked");
    assert_eq!(untracked_notice.message, None);
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    _ = harness
        .invoke_goal("session-deleted", "Track then delete")
        .await;
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(1)
    );
    assert!(store.delete("session-deleted").expect("delete disk file"));

    _ = harness
        .invoke_session_end(
            "session-deleted",
            Some(SESSION_END_REASON_CLOSE),
            Some(false),
        )
        .await;
    let deleted_notice = harness.notices.last().expect("deleted clear notice");
    assert_eq!(deleted_notice.key, "goal:session-deleted");
    assert_eq!(deleted_notice.message, None);
    assert_eq!(
        harness.standing_states.last().map(|s| s.active_count),
        Some(0)
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn crash_restart_stop_hook_resumes_active_goal_and_restores_standing_state() {
    let dir = TempDir::new().expect("tempdir");
    let store = GoalStore::new(dir.path().to_path_buf());
    let config = config_with_temp_store(&dir);

    let persisted = GoalState::new(
        "Continue after plugin crash".to_owned(),
        &config,
        GoalBudgetOverrides {
            rounds: Some(5),
            ..GoalBudgetOverrides::default()
        },
        now_epoch_ms(),
    );
    store
        .save("session-live", &persisted)
        .expect("save active goal");

    let mut harness = TestHarness::spawn(config);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    assert_eq!(
        harness.standing_states,
        Vec::<HostStandingStateParams>::new()
    );
    assert_eq!(harness.notices, Vec::<HostNoticeParams>::new());

    let mut on_continue = |_params: HostCompleteParams| {
        Ok(HostCompleteResult {
            content: r#"{"verdict": "continue", "reason": "Still running tests.", "next_step": "Run remaining tests."}"#.to_owned(),
            stop_reason: Some("end_turn".to_owned()),
        })
    };
    let hook_res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp")
                .with_session_id(Some("session-live".to_owned()))
                .with_last_assistant_message(Some("Partial progress.".to_owned())),
            Some(&mut on_continue),
        )
        .await;
    assert!(!hook_res.block);
    assert_eq!(hook_res.reason, None);
    assert_eq!(
        harness.enqueued.last().map(|p| p.prompt.as_str()),
        Some("Run remaining tests.")
    );
    assert_eq!(
        harness.standing_states,
        vec![HostStandingStateParams { active_count: 1 }]
    );
    let notice = harness.notices.last().expect("re-emitted notice");
    assert_eq!(notice.key, "goal:session-live");
    assert_eq!(notice.message.as_deref(), Some("Goal active (1/5)"));
    assert_eq!(notice.session_id.as_deref(), Some("session-live"));

    let updated = store.load("session-live").expect("load").expect("state");
    assert_eq!(updated.status, GoalStatus::Active);
    assert_eq!(updated.rounds_started, 1);

    harness.shutdown().await;
}

#[tokio::test]
async fn stop_hook_ignores_subagent_without_verifying_or_mutating_goal() {
    let dir = TempDir::new().expect("tempdir");
    let store = GoalStore::new(dir.path().to_path_buf());
    let mut config = config_with_temp_store(&dir);
    config.completeness_gate = Some(CompletenessGateConfig {
        enabled: Some(true),
        ..CompletenessGateConfig::default()
    });

    let mut harness = TestHarness::spawn(config);
    let _: PluginManifest = harness.call("initialize", json!({})).await;
    _ = harness
        .invoke_goal("session-parent", "Finish the task")
        .await;

    let mut on_complete = |_params: HostCompleteParams| -> Result<HostCompleteResult, String> {
        panic!("subagent Stop hook must not trigger verifier completion");
    };
    let hook_res = harness
        .invoke_stop_with(
            HookInput::stop("/tmp")
                .with_session_id(Some("session-parent".to_owned()))
                .with_is_subagent(true)
                .with_last_assistant_message(Some("Subagent finished.".to_owned())),
            Some(&mut on_complete),
        )
        .await;

    assert!(!hook_res.block);
    assert_eq!(hook_res.reason, None);
    assert_eq!(harness.enqueued, Vec::<HostEnqueuePromptParams>::new());

    let state = store
        .load("session-parent")
        .expect("load")
        .expect("goal state");
    assert_eq!(state.status, GoalStatus::Active);
    assert_eq!(state.rounds_started, 0);

    harness.shutdown().await;
}
