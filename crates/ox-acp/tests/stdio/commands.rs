//! Slash command catalog, immediate mid-turn commands, `/compact`, skills, and plugin commands.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream;
use ox_acp::{AcpSession, SessionHostConfig};
use ox_core::agent::AgentConfig;
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire};
use ox_core::config::{AttachmentsConfig, CompactionConfig};
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
use ox_core::message::ContentBlock;
use ox_core::plugin::{PluginLifecycleEvent, PluginManager, PluginManifest};
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT,
    text_turn,
};
use serde_json::json;
use tempfile::TempDir;

use super::support::{
    StubDoctorRunner, TestHarness, assert_restarted_pong_updates, command_names,
    connect_compact_and_prompt_plugins, connect_dash_display_plugin,
    connect_restartable_helper_plugin, make_test_model_resolver, make_test_skills,
    make_two_provider_model_resolver, send_prompt_and_read_reply,
};

#[tokio::test]
async fn available_commands_update_emitted_across_lifecycle_and_plugin_restart() -> Result<()> {
    let dir = TempDir::new()?;
    let skills = make_test_skills(dir.path(), true)?;
    let plugins = Arc::new(PluginManager::from_clients(vec![
        connect_restartable_helper_plugin().await,
    ]));
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let (lifecycle_tx, lifecycle_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    config.session_store = Some(Arc::clone(&store));
    config.plugin_lifecycle_rx = Some(lifecycle_rx);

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
async fn model_switch_updates_model_and_omits_provider_in_context() -> Result<()> {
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
    assert!(
        before.contains(&format!("**Model**: {TEST_MODEL}")),
        "{before}"
    );
    assert!(!before.contains("(test-provider)"), "{before}");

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
    assert!(
        after.contains(&format!("**Model**: {TEST_MODEL_ALT}")),
        "{after}"
    );
    assert!(!after.contains("(alt-provider)"), "{after}");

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
