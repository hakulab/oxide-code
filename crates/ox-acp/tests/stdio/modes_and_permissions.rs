//! Session mode switching, config options, `ExitPlanMode`, permissions, usage, and diff tests.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use indoc::indoc;
use ox_acp::{AcpSession, SessionHostConfig};
use ox_core::agent::AgentConfig;
use ox_core::catalog::ModelPricing;
use ox_core::client::{ReasoningEffort, ResponseEvent, StopReason, Usage, Wire};
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::permissions::SessionMode;
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, events_turn, text_turn,
    tool_call_turn,
};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolRegistry};
use ox_jsonrpc::INVALID_PARAMS;
use serde_json::json;
use tempfile::TempDir;

use super::support::{
    StubBashTool, StubDiffTool, StubReadTool, StubWriteTool, TestHarness, make_agent,
    make_test_model_resolver,
};

#[tokio::test]
async fn session_new_and_load_advertise_modes_and_config_options_with_and_without_classifier()
-> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));

    let wire_plain = Arc::new(ScriptedWire::from_turns([]));
    let wire_plain_dyn: Arc<dyn Wire> = wire_plain.clone();
    let cwd = dir.path().to_path_buf();
    let mut plain_cfg = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    plain_cfg.session_store = Some(Arc::clone(&store));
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
    assert_eq!(config_options.len(), 4);
    assert_eq!(config_options[0]["id"], "mode");
    assert_eq!(config_options[0]["category"], "mode");
    assert_eq!(config_options[0]["currentValue"], "manual");
    assert_eq!(config_options[1]["id"], "model");
    assert_eq!(config_options[1]["category"], "model");
    assert_eq!(config_options[1]["currentValue"], "primary");
    assert_eq!(config_options[2]["id"], "thought_level");
    assert_eq!(config_options[2]["category"], "thought_level");
    assert_eq!(config_options[2]["currentValue"], "default");
    assert_eq!(config_options[3]["id"], "max_parallel_tool_calls");
    assert_eq!(config_options[3]["category"], "other");
    assert_eq!(config_options[3]["currentValue"], "unlimited");
    plain_harness.finish().await?;

    let wire_classifier = Arc::new(ScriptedWire::from_turns([]));
    let wire_classifier_dyn: Arc<dyn Wire> = wire_classifier.clone();
    let cwd2 = dir.path().to_path_buf();
    let mut classifier_cfg = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
    classifier_cfg.session_store = Some(Arc::clone(&store));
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
    assert_eq!(updated_options.len(), 3);
    assert_eq!(updated_options[1]["currentValue"], "plain");
    assert_eq!(updated_options[2]["id"], "max_parallel_tool_calls");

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

#[tokio::test]
async fn session_set_config_option_updates_max_parallel_tool_calls_with_validation() -> Result<()> {
    let dir = TempDir::new()?;
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        let agent = make_agent(Arc::clone(&wire), req.cwd.unwrap_or_else(|| cwd.clone()));
        Ok(AcpSession::new(agent))
    });

    let session_id = harness.new_session(1).await?;

    harness
        .send_set_config_option(2, &session_id, "max_parallel_tool_calls", "4")
        .await?;
    let cfg_update = harness.read().await?;
    assert_eq!(
        cfg_update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let resp = harness.read().await?;
    assert_eq!(resp["id"], 2);
    let opt = resp["result"]["configOptions"]
        .as_array()
        .expect("configOptions")
        .iter()
        .find(|item| item["id"] == "max_parallel_tool_calls")
        .expect("max_parallel_tool_calls option");
    assert_eq!(opt["currentValue"], "4");

    harness
        .send_set_config_option(3, &session_id, "max_parallel_tool_calls", "unlimited")
        .await?;
    assert_eq!(
        harness.read().await?["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    let resp = harness.read().await?;
    assert_eq!(resp["id"], 3);
    let opt = resp["result"]["configOptions"]
        .as_array()
        .expect("configOptions")
        .iter()
        .find(|item| item["id"] == "max_parallel_tool_calls")
        .expect("max_parallel_tool_calls option");
    assert_eq!(opt["currentValue"], "unlimited");

    harness
        .send_set_config_option(4, &session_id, "max_parallel_tool_calls", "0")
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness
        .send_set_config_option(5, &session_id, "max_parallel_tool_calls", "abc")
        .await?;
    assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

    harness.finish().await
}
