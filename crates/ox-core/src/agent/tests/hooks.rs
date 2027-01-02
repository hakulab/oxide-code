use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::hooks::build_stop_hook_recent_messages;
use super::super::{
    Agent, AgentConfig, AgentEvent, AgentStopReason, PermissionHandler, PermissionRequest,
    RunOptions, SessionMode,
};
use super::{FixedPermissionHandler, GatedStreamWire, stub_file_tools_registry};
use crate::catalog::ModelPricing;
use crate::client::{ClientError, ResponseEvent, StopReason, Usage, Wire};
use crate::hooks::{HookErrorPolicy, HookEvent, HookInput, HookRunner, PermissionDecision};
use crate::message::{AttachmentSource, ContentBlock, Message, Role};
use crate::plugin::{
    PluginHookSubscription, PluginManifest, ToolDefinition, WireAttachmentSource, WireContentBlock,
    WireRole, register_plugin_tools,
};
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_PROVIDER,
    command_hook, events_turn, fixture_script, hook_response, mock_hook_command, test_manifest,
    text_turn, tool_call_turn,
};
use crate::tools::{EXIT_PLAN_MODE_TOOL_NAME, Tool, ToolContext, ToolOutput, ToolRegistry};

#[tokio::test]
async fn lifecycle_hooks_fire_and_inject_context() {
    let dir = tempdir().expect("create tempdir");
    let log_file = dir.path().join("events.log");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_ctx",
            "write",
            json!({ "path": "note.txt", "content": "hi\n" }),
        ),
        text_turn("All set."),
    ]));

    let log_path = log_file.to_string_lossy();
    let session_payload = json!({ "systemMessage": "session-ctx" });
    let prompt_payload = json!({ "hookSpecificOutput": { "additionalContext": "prompt-ctx" } });

    let hooks = HookRunner::new(vec![
        command_hook(
            HookEvent::SessionStart,
            None,
            mock_hook_command(&[
                "log",
                &log_path,
                "SessionStart",
                "--reply",
                &session_payload.to_string(),
            ]),
        ),
        command_hook(
            HookEvent::UserPromptSubmit,
            None,
            mock_hook_command(&[
                "log",
                &log_path,
                "UserPromptSubmit",
                "--reply",
                &prompt_payload.to_string(),
            ]),
        ),
        command_hook(
            HookEvent::PreToolUse,
            Some("wri*"),
            hook_response(r#"{"systemMessage":"pre-ctx"}"#),
        ),
        command_hook(
            HookEvent::PostToolUse,
            Some("wri*"),
            hook_response(r#"{"hookSpecificOutput":{"additionalContext":"post-ctx"}}"#),
        ),
        command_hook(
            HookEvent::TurnEnd,
            None,
            mock_hook_command(&["log", &log_path, "TurnEnd"]),
        ),
        command_hook(
            HookEvent::SessionEnd,
            None,
            mock_hook_command(&["log", &log_path, "SessionEnd"]),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .system("base-system")
        .session_mode(super::super::SessionMode::Yolo)
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write note")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        &events[1],
        AgentEvent::ToolResult { content, is_error, .. }
            if !*is_error && content.contains("pre-ctx") && content.contains("post-ctx")
    ));

    let recorded = wire.recorded_requests();
    assert_eq!(
        recorded[0].system.as_deref(),
        Some("base-system\n\nsession-ctx")
    );
    assert!(recorded[0].messages[0].content.iter().any(|b| matches!(
        b,
        ContentBlock::Text { text } if text == "prompt-ctx"
    )));

    let log = std::fs::read_to_string(&log_file).expect("read lifecycle log");
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        vec![
            "SessionStart",
            "UserPromptSubmit",
            "TurnEnd",
            "TurnEnd",
            "SessionEnd"
        ]
    );
}

#[tokio::test]
async fn pre_tool_use_updates_input_and_post_tool_use_fires() {
    let dir = tempdir().expect("create tempdir");
    let post_marker = dir.path().join("post.txt");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_rewrite",
            "write",
            json!({ "path": "orig.txt", "content": "orig\n" }),
        ),
        text_turn("Done."),
    ]));

    let post_marker_path = post_marker.to_string_lossy();
    let hooks = HookRunner::new(vec![
        command_hook(
            HookEvent::PreToolUse,
            Some("write"),
            hook_response(
                r#"{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}"#,
            ),
        ),
        command_hook(
            HookEvent::PostToolUse,
            Some("write"),
            mock_hook_command(&["capture", &post_marker_path]),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .session_mode(super::super::SessionMode::Yolo)
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write")], RunOptions::default())
        .collect()
        .await;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));
    assert!(!dir.path().join("orig.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rewritten.txt")).expect("read rewritten"),
        "updated\n"
    );
    let post_payload = std::fs::read_to_string(&post_marker).expect("read post payload");
    assert!(post_payload.contains("PostToolUse"));
    assert!(post_payload.contains("rewritten.txt"));
}

#[tokio::test]
async fn post_tool_use_receives_last_assistant_message_from_same_turn() {
    let dir = tempdir().expect("create tempdir");
    let post_marker = dir.path().join("post-msg.json");
    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::TextDelta("Writing the file now.".into()),
            ResponseEvent::ToolCall {
                id: "call_post_msg".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hi\n" }),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("All set."),
    ]));

    let post_marker_path = post_marker.to_string_lossy();
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::PostToolUse,
        Some("write"),
        mock_hook_command(&["capture", &post_marker_path]),
    )]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .session_mode(super::super::SessionMode::Yolo)
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write note")], RunOptions::default())
        .collect()
        .await;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));

    let post_payload = std::fs::read_to_string(&post_marker).expect("read post payload");
    let parsed: crate::hooks::HookInput =
        serde_json::from_str(&post_payload).expect("parse PostToolUse HookInput");
    assert_eq!(parsed.event, HookEvent::PostToolUse);
    assert_eq!(
        parsed.last_assistant_message.as_deref(),
        Some("Writing the file now.")
    );
}

#[tokio::test]
async fn pre_tool_use_hook_blocks_tool_and_stop_hook_fires() {
    let dir = tempdir().expect("create tempdir");
    let stop_marker = dir.path().join("stop.txt");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_blocked",
            "write",
            json!({ "path": "forbidden.txt", "content": "nope\n" }),
        ),
        text_turn("Understood."),
    ]));

    let stop_marker_path = stop_marker.to_string_lossy();
    let hooks = HookRunner::new(vec![
        command_hook(
            HookEvent::PreToolUse,
            Some("write"),
            mock_hook_command(&["block", "--stderr", "writes disabled"]),
        ),
        command_hook(
            HookEvent::Stop,
            None,
            mock_hook_command(&["log", &stop_marker_path, "stopped"]),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .session_mode(super::super::SessionMode::Yolo)
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        &events[1],
        AgentEvent::ToolResult { call_id, is_error, content, .. }
            if call_id == "call_blocked"
                && *is_error
                && content == "Blocked by hook: writes disabled"
    ));
    assert!(!dir.path().join("forbidden.txt").exists());
    assert_eq!(
        std::fs::read_to_string(&stop_marker).expect("read stop marker"),
        "stopped\n"
    );
}

#[tokio::test]
async fn user_prompt_submit_blocks_run_and_fires_session_end() {
    let dir = tempdir().expect("create tempdir");
    let end_marker = dir.path().join("ended.txt");
    let wire = Arc::new(ScriptedWire::empty());

    let end_marker_path = end_marker.to_string_lossy();
    let mut block_prompt = command_hook(
        HookEvent::UserPromptSubmit,
        None,
        mock_hook_command(&["fail", "disallowed prompt"]),
    );
    block_prompt.on_error = HookErrorPolicy::Block;
    let hooks = HookRunner::new(vec![
        block_prompt,
        command_hook(
            HookEvent::SessionEnd,
            None,
            mock_hook_command(&["log", &end_marker_path, "ended"]),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("secret")], RunOptions::default())
        .collect()
        .await;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        AgentEvent::PromptRejected { reason } if reason.contains("disallowed prompt")
    ));
    assert_eq!(wire.recorded_requests().len(), 0);
    assert_eq!(
        std::fs::read_to_string(&end_marker).expect("read end marker"),
        "ended\n"
    );
}

#[tokio::test]
async fn permission_request_hook_and_fallback_handler_gate_tool_calls() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("note.txt"), "hello").expect("write note");
    let registry = Arc::new(stub_file_tools_registry());

    let allow = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
    let deny = r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"disallowed"}}"#;
    let ask =
        r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"check"}}"#;

    let cases = [
        (
            "hook deny overrides fallback allow",
            Some(("read", deny)),
            Some(PermissionDecision::Allow),
            true,
            "Permission denied: disallowed",
        ),
        (
            "hook allow short-circuits fallback deny",
            Some(("read", allow)),
            Some(PermissionDecision::Deny),
            false,
            "hello",
        ),
        (
            "hook ask with fallback allow",
            Some(("*", ask)),
            Some(PermissionDecision::Allow),
            false,
            "hello",
        ),
        (
            "hook ask with fallback deny",
            Some(("*", ask)),
            Some(PermissionDecision::Deny),
            true,
            "Permission denied",
        ),
        (
            "hook ask with fallback ask fails closed",
            Some(("*", ask)),
            Some(PermissionDecision::Ask),
            true,
            "approval required",
        ),
        (
            "hook ask without fallback fails closed",
            Some(("*", ask)),
            None,
            true,
            "approval required (check)",
        ),
        (
            "no hook with fallback allow",
            None,
            Some(PermissionDecision::Allow),
            false,
            "hello",
        ),
        (
            "no hook with fallback deny",
            None,
            Some(PermissionDecision::Deny),
            true,
            "Permission denied",
        ),
        (
            "no hook with fallback ask fails closed",
            None,
            Some(PermissionDecision::Ask),
            true,
            "approval required",
        ),
    ];

    for (label, hook, handler, expect_error, expect_substr) in cases {
        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(single_read_tool_wire())
            .tools_arc(Arc::clone(&registry))
            .build();
        if let Some((matcher, response)) = hook {
            agent = agent.with_hooks(permission_hook_runner(matcher, response));
        }
        if let Some(decision) = handler {
            agent = agent.with_permission_handler(Arc::new(FixedPermissionHandler(decision)));
        }

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("hi")], RunOptions::default())
            .collect()
            .await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::ToolResult { content, is_error, .. }
                if *is_error == expect_error && content.contains(expect_substr)
            )),
            "case `{label}` expected is_error={expect_error} containing `{expect_substr}`"
        );
    }
}

#[tokio::test]
async fn pre_compact_hook_returns_compaction_guidance() {
    let dir = tempdir().expect("create tempdir");
    let recorded_input = dir.path().join("pre_compact.json");
    let recorded_path = recorded_input.to_string_lossy();
    let compact_hooks = HookRunner::new(vec![command_hook(
        HookEvent::PreCompact,
        None,
        mock_hook_command(&[
            "capture",
            &recorded_path,
            "--reply",
            r#"{"systemMessage":"Keep error traces."}"#,
        ]),
    )]);
    let agent = Agent::new(
        Arc::new(ScriptedWire::from_turns([])),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path().to_path_buf()).with_session_id("session-no-store"),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(compact_hooks);
    let session_id = agent.runtime.session_id();
    assert_eq!(
        super::super::compaction::run_pre_compact_hooks(
            &agent.runtime.hooks,
            super::super::compaction::PreCompactHookRequest {
                cwd: &agent.runtime.tool_ctx.cwd,
                trusted: agent.runtime.tool_ctx.trusted,
                session_id: session_id.as_deref(),
                trigger: crate::compaction::CompactionTrigger::Manual,
                custom_instructions: None,
                active_context_tags: Vec::new(),
                pinned_context: Vec::new(),
            },
        )
        .await
        .guidance
        .as_deref(),
        Some("Keep error traces.")
    );
    let payload = std::fs::read_to_string(&recorded_input).expect("read PreCompact hook payload");
    assert!(
        payload.contains(r#""session_id":"session-no-store""#),
        "PreCompact hook should receive tool_ctx session_id without SessionStore: {payload}"
    );
}

#[tokio::test]
async fn run_with_cancel_aborts_in_flight_stream_and_fires_session_end_hook() {
    let dir = tempdir().expect("create tempdir");
    let log_file = dir.path().join("hooks.log");
    let log_path = log_file.to_string_lossy();
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::SessionEnd,
        None,
        mock_hook_command(&["log", &log_path, "SessionEnd"]),
    )]);

    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let wire = Arc::new(GatedStreamWire::new(
        vec![vec![ResponseEvent::TextDelta("partial".into())]],
        true,
        Arc::clone(&first_chunk_sent),
    ));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .build()
        .with_hooks(hooks);

    let cancel = super::super::CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        first_chunk_sent.notified().await;
        cancel_clone.cancel();
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("hi")],
            RunOptions::default().with_cancel(cancel),
        )
        .collect()
        .await;

    assert!(events.contains(&AgentEvent::TextDelta("partial".into())));
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let log = std::fs::read_to_string(&log_file).expect("read hook log");
    assert_eq!(log.trim(), "SessionEnd");
}

#[tokio::test]
async fn stop_hook_blocks_and_continues_with_session_and_assistant_context() {
    let dir = tempdir().expect("create tempdir");
    let payloads_file = dir.path().join("stop-payloads.jsonl");
    let end_log = dir.path().join("session-end.log");
    let store = Arc::new(std::sync::Mutex::new(
        crate::session::SessionStore::open_in_memory().expect("open session store"),
    ));
    let session_id = "session-stop-test";
    store
        .lock()
        .expect("lock store")
        .create_session(
            session_id,
            "stop test",
            crate::test_support::TEST_MODEL,
            &dir.path().display().to_string(),
        )
        .expect("create session");

    let payloads_path = payloads_file.to_string_lossy();
    let end_log_path = end_log.to_string_lossy();
    let stop_command = vec![
        "sh".into(),
        fixture_script("stop_hook.sh").display().to_string(),
        payloads_path.into_owned(),
    ];
    let hooks = HookRunner::new(vec![
        command_hook(HookEvent::Stop, None, stop_command),
        command_hook(
            HookEvent::SessionEnd,
            None,
            mock_hook_command(&["append", &end_log_path]),
        ),
    ]);

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first draft"),
        text_turn("tests pass now"),
    ]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_hooks(hooks)
        .with_session(store, session_id);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("implement feature")],
            RunOptions::default(),
        )
        .collect()
        .await;

    let done = events.iter().find_map(|event| match event {
        AgentEvent::Done {
            reason,
            turns,
            messages,
        } => Some((reason, *turns, messages)),
        _ => None,
    });
    let (reason, turns, messages) = done.expect("Done event");
    assert_eq!(reason, &AgentStopReason::Completed(StopReason::EndTurn));
    assert_eq!(turns, 2);
    assert!(messages.iter().any(|msg| {
        msg.role == Role::User
            && msg.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text == "Stop blocked by hook: run cargo test before stopping"
            ))
    }));

    let stop_lines = read_jsonl_hook_inputs(&payloads_file);
    assert_eq!(stop_lines.len(), 2);
    assert_eq!(stop_lines[0].session_id.as_deref(), Some(session_id));
    assert_eq!(
        stop_lines[0].last_assistant_message.as_deref(),
        Some("first draft")
    );
    assert_eq!(stop_lines[0].stop_block_count, Some(0));
    assert_eq!(
        stop_lines[1].last_assistant_message.as_deref(),
        Some("tests pass now")
    );
    assert_eq!(stop_lines[1].stop_block_count, Some(1));

    let end_lines = read_jsonl_hook_inputs(&end_log);
    assert_eq!(end_lines.len(), 1);
    assert_eq!(end_lines[0].session_id.as_deref(), Some(session_id));
}

#[tokio::test]
async fn stop_hook_respects_max_stop_blocks_and_max_turns() {
    let dir = tempdir().expect("create tempdir");
    let cases = [
        ("max_stop_blocks cap", 2, 10, 3),
        ("max_turns cap", 5, 2, 2),
        ("disabled stop blocks", 0, 10, 1),
    ];

    for (label, max_stop_blocks, max_turns, expected_turns) in cases {
        let end_log = dir.path().join(format!("{label}.end"));
        let end_log_path = end_log.to_string_lossy();
        let hooks = HookRunner::new(vec![
            command_hook(
                HookEvent::Stop,
                None,
                mock_hook_command(&["block", "--stderr", "still incomplete"]),
            ),
            command_hook(
                HookEvent::SessionEnd,
                None,
                mock_hook_command(&["log", &end_log_path, "end"]),
            ),
        ]);
        let turns_script: Vec<_> = (0..=expected_turns)
            .map(|idx| text_turn(format!("attempt {idx}")))
            .collect();
        let wire = Arc::new(ScriptedWire::from_turns(turns_script));
        let mut config = AgentConfig::new(crate::test_support::TEST_MODEL);
        config.max_turns = Some(max_turns);
        config.max_stop_blocks = max_stop_blocks;

        let agent = Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            config,
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("work")], RunOptions::default())
            .collect()
            .await;

        let turns = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::Done { turns, .. } => Some(*turns),
                _ => None,
            })
            .unwrap_or_else(|| panic!("case `{label}` expected Done"));
        assert_eq!(turns, expected_turns, "case `{label}`");
        assert_eq!(
            std::fs::read_to_string(&end_log)
                .expect("read end log")
                .lines()
                .count(),
            1,
            "case `{label}` should fire SessionEnd once"
        );
    }
}

#[tokio::test]
async fn headless_agent_run_never_fires_prompt_wait_hook() {
    let dir = tempdir().expect("create tempdir");
    let log_file = dir.path().join("prompt_wait.log");
    let log_path = log_file.to_string_lossy();
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::PromptWait,
        None,
        mock_hook_command(&["log", &log_path, "PromptWait"]),
    )]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(single_read_tool_wire())
        .tools(stub_file_tools_registry())
        .build()
        .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("read note")], RunOptions::default())
        .collect()
        .await;

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );
    assert!(
        !log_file.exists(),
        "PromptWait must never fire during headless Agent::run"
    );
}

#[tokio::test]
async fn pre_tool_use_block_emits_tool_call_start_and_error_without_permission_or_execution() {
    let dir = tempdir().expect("create tempdir");
    let perm_hook_marker = dir.path().join("perm-hook.ran");
    let perm_marker_path = perm_hook_marker.to_string_lossy();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::new(AtomicUsize::new(0));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingWriteTool(Arc::clone(&tool_calls))));

    let hooks = HookRunner::new(vec![
        command_hook(
            HookEvent::PreToolUse,
            Some("write"),
            mock_hook_command(&["block", "--stderr", "blocked by pre-hook"]),
        ),
        command_hook(
            HookEvent::PermissionRequest,
            Some("write"),
            mock_hook_command(&[
                "log",
                &perm_marker_path,
                "ran",
                "--reply",
                r#"{"hookSpecificOutput":{"permissionDecision":"ask"}}"#,
            ]),
        ),
    ]);

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_pre_block",
            "write",
            json!({ "path": "secret.txt", "content": "nope" }),
        ),
        text_turn("Done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build()
        .with_hooks(hooks)
        .with_permission_handler(Arc::new(CountingPermissionHandler(Arc::clone(
            &handler_calls,
        ))));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write secret")], RunOptions::default())
        .collect()
        .await;

    let start_idx = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                AgentEvent::ToolCallStart { id, name, summary, .. }
                    if id == "call_pre_block"
                        && name == "write"
                        && summary.as_deref() == Some("secret.txt")
            )
        })
        .expect("expected ToolCallStart event");
    let result_idx = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                AgentEvent::ToolResult { call_id, is_error, content, .. }
                    if call_id == "call_pre_block"
                        && *is_error
                        && content.contains("blocked by pre-hook")
            )
        })
        .expect("expected error ToolResult event");
    assert!(start_idx < result_idx);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);
    assert!(
        !perm_hook_marker.exists(),
        "PermissionRequest hook must not run after PreToolUse block"
    );
}

#[tokio::test]
async fn agent_workspace_trust_propagates_to_plugin_tools_and_hooks() {
    for trusted in [None, Some(false), Some(true)] {
        let dir = tempdir().expect("tempdir");
        let seen_tools = Arc::new(Mutex::new(Vec::new()));
        let seen_tools_ref = Arc::clone(&seen_tools);
        let seen_hooks = Arc::new(Mutex::new(Vec::new()));
        let seen_hooks_ref = Arc::clone(&seen_hooks);

        let mut manifest = test_manifest("trust-agent-plugin");
        manifest.tools.push(ToolDefinition {
            name: "read".into(),
            description: "Probe tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        });
        manifest.hooks.extend([
            PluginHookSubscription {
                event: HookEvent::SessionStart,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::SessionEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
        ]);

        let client = Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("tool/call", move |params| {
                    seen_tools_ref.lock().unwrap().push(params);
                    ScriptedReply::Result(json!({ "content": "ok" }))
                })
                .on_request("hook/invoke", move |params| {
                    seen_hooks_ref.lock().unwrap().push(params);
                    ScriptedReply::Result(json!({}))
                })
                .connect()
                .await
                .unwrap(),
        );

        let mut registry = ToolRegistry::new();
        register_plugin_tools(&mut registry, &client);
        let hooks = HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&client)]);

        let mut agent = Agent::new(
            single_read_tool_wire(),
            Arc::new(registry),
            ToolContext::new(dir.path()),
            AgentConfig::new(TEST_MODEL),
        )
        .with_hooks(hooks);
        if let Some(value) = trusted {
            agent = agent.with_workspace_trust(value);
        }

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("go")], RunOptions::default())
            .collect()
            .await;
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Done { .. })),
            "trusted={trusted:?}"
        );

        let expected = trusted.map(|value| json!(value));
        let tool_calls = seen_tools.lock().unwrap();
        assert_eq!(tool_calls.len(), 1, "trusted={trusted:?}");
        assert_eq!(
            tool_calls[0].get("trusted").cloned(),
            expected,
            "tool/call trusted={trusted:?}"
        );

        let hook_calls = seen_hooks.lock().unwrap();
        assert_eq!(hook_calls.len(), 4, "trusted={trusted:?}");
        for payload in hook_calls.iter() {
            assert_eq!(
                payload.get("trusted").cloned(),
                expected,
                "hook/invoke event={:?} trusted={trusted:?}",
                payload.get("event")
            );
        }
    }
}

#[tokio::test]
async fn agent_emits_turn_end_and_post_tool_use_telemetry_for_completed_and_failed_turns() {
    let dir = tempfile::TempDir::new().unwrap();
    let (client, recorded) = connect_telemetry_probe_plugin().await;
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        Ok(vec![
            Ok(ResponseEvent::TextDelta("checking".into())),
            Ok(ResponseEvent::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: json!({ "path": "a.txt" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Usage(Usage {
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_tokens: 200,
                cache_write_tokens: 100,
                reasoning_tokens: 50,
            })),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Err(ClientError::HttpStatus {
            status: 500,
            body: "upstream failure".into(),
        }),
    ]));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(CountingWriteTool(Arc::new(AtomicUsize::new(0)))));
    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.session_mode = super::super::SessionMode::Yolo;
    cfg.provider = Some(TEST_PROVIDER.to_owned());
    cfg.pricing = Some(ModelPricing {
        input: 2.0,
        output: 10.0,
        cache_read: 0.5,
        cache_write: 4.0,
    });

    let agent = Agent::new(wire, Arc::new(registry), ToolContext::new(dir.path()), cfg)
        .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![client]));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Error(_))));

    let hooks = recorded.lock().unwrap();
    assert_eq!(
        hooks.len(),
        3,
        "expected TurnEnd, PostToolUse, failed TurnEnd"
    );

    let turn_ok = &hooks[0];
    assert_eq!(turn_ok.event, HookEvent::TurnEnd);
    assert_eq!(turn_ok.turn, Some(1));
    assert_eq!(turn_ok.model.as_deref(), Some(TEST_MODEL));
    assert_eq!(turn_ok.provider.as_deref(), Some(TEST_PROVIDER));
    assert_eq!(turn_ok.is_error, Some(false));
    assert!(turn_ok.duration_ms.is_some());
    assert!(turn_ok.ttft_ms.is_some());
    assert_eq!(turn_ok.is_subagent, Some(false));
    assert_eq!(turn_ok.agent_profile, None);
    let usage = turn_ok.usage.as_ref().expect("usage on completed turn");
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
            usage.reasoning_tokens,
        ),
        (1_000, 500, 200, 100, 50)
    );
    assert!(
        (usage.cost_usd.expect("cost_usd should be computed") - 0.0075).abs() < 1e-9,
        "unexpected cost_usd: {:?}",
        usage.cost_usd
    );

    let post_tool = &hooks[1];
    assert_eq!(post_tool.event, HookEvent::PostToolUse);
    assert_eq!(post_tool.tool_name.as_deref(), Some("write"));
    assert_eq!(post_tool.tool_output.as_deref(), Some("ran"));
    assert_eq!(post_tool.tool_is_error, Some(false));
    assert!(post_tool.duration_ms.is_some());

    let turn_err = &hooks[2];
    assert_eq!(turn_err.event, HookEvent::TurnEnd);
    assert_eq!(turn_err.turn, Some(2));
    assert_eq!(turn_err.model.as_deref(), Some(TEST_MODEL));
    assert_eq!(turn_err.provider.as_deref(), Some(TEST_PROVIDER));
    assert_eq!(turn_err.usage, None);
    assert_eq!(turn_err.is_error, Some(true));
    assert!(turn_err.duration_ms.is_some());
    assert_eq!(turn_err.ttft_ms, None);
    assert_eq!(turn_err.is_subagent, Some(false));
    assert_eq!(turn_err.agent_profile, None);
}

#[tokio::test]
async fn turn_end_hook_reports_agent_profile_and_subagent_attribution() {
    let dir = tempdir().unwrap();

    let (client, recorded) = connect_telemetry_probe_plugin().await;
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("root profiled")]));
    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.agent_profile = Some("reviewer".to_owned());

    let root = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        cfg,
    )
    .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&client)]));
    _ = root
        .run(vec![Message::user("check")], RunOptions::default())
        .collect::<Vec<_>>()
        .await;

    let teammate_wire = Arc::new(ScriptedWire::from_turns([text_turn("teammate reply")]));
    let mut teammate_cfg = AgentConfig::new(TEST_MODEL);
    teammate_cfg.agent_profile = Some("worker".to_owned());
    let teammate = Agent::new(
        teammate_wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()).with_agent_id("teammate:alpha"),
        teammate_cfg,
    )
    .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![client]));
    _ = teammate
        .run(vec![Message::user("work")], RunOptions::default())
        .collect::<Vec<_>>()
        .await;

    let hooks = recorded.lock().unwrap();
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[0].event, HookEvent::TurnEnd);
    assert_eq!(hooks[0].is_subagent, Some(false));
    assert_eq!(hooks[0].agent_profile.as_deref(), Some("reviewer"));
    assert_eq!(hooks[1].event, HookEvent::TurnEnd);
    assert_eq!(hooks[1].is_subagent, Some(true));
    assert_eq!(hooks[1].agent_profile.as_deref(), Some("worker"));
}

async fn connect_telemetry_probe_plugin() -> (
    Arc<crate::plugin::PluginClient>,
    Arc<std::sync::Mutex<Vec<crate::hooks::HookInput>>>,
) {
    let recorded = Arc::new(std::sync::Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);
    let mut manifest = test_manifest("telemetry-probe");
    manifest.hooks = vec![
        PluginHookSubscription {
            event: HookEvent::TurnEnd,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        },
        PluginHookSubscription {
            event: HookEvent::PostToolUse,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        },
    ];
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                let input: HookInput = serde_json::from_value(params).expect("parse HookInput");
                recorded_cb.lock().unwrap().push(input);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .expect("connect telemetry plugin"),
    );
    (client, recorded)
}

struct CountingWriteTool(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl crate::tools::Tool for CountingWriteTool {
    fn spec(&self) -> crate::message::ToolSpec {
        crate::message::ToolSpec {
            name: "write".into(),
            description: "counting write".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolOutput::ok("ran"))
    }
}

struct CountingPermissionHandler(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl super::super::PermissionHandler for CountingPermissionHandler {
    async fn check(&self, _request: &super::super::PermissionRequest<'_>) -> PermissionDecision {
        self.0.fetch_add(1, Ordering::SeqCst);
        PermissionDecision::Allow
    }
}

fn single_read_tool_wire() -> Arc<dyn Wire> {
    Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "note.txt" })),
        text_turn("ok"),
    ]))
}

fn permission_hook_runner(matcher: &str, response: &str) -> HookRunner {
    HookRunner::new(vec![command_hook(
        HookEvent::PermissionRequest,
        Some(matcher),
        hook_response(response),
    )])
}

fn read_jsonl_hook_inputs(path: &std::path::Path) -> Vec<crate::hooks::HookInput> {
    std::fs::read_to_string(path)
        .expect("read hook payload log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse hook payload"))
        .collect()
}

#[tokio::test]
async fn plan_mode_filters_tools_injects_guidance_and_gates_exit_plan_mode_on_user_approval() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "write", json!({ "path": "a.txt" })),
        tool_call_turn(
            "c2",
            crate::tools::EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Refactor parser" }),
        ),
        tool_call_turn("c3", "write", json!({ "path": "a.txt" })),
        text_turn("done"),
    ]));

    let write_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(
        crate::test_support::StubTool::new("read").read_only(),
    ));
    tools.register(Arc::new(CountingWriteTool(Arc::clone(&write_calls))));

    let approval_calls = Arc::new(AtomicUsize::new(0));
    let mut config = AgentConfig::new(TEST_MODEL);
    config.session_mode = super::super::SessionMode::Plan;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(tools),
        ToolContext::new(dir.path()),
        config,
    )
    .with_permission_handler(Arc::new(CountingPermissionHandler(Arc::clone(
        &approval_calls,
    ))));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("plan this")], RunOptions::default())
        .collect()
        .await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 4);
    let turn1_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        turn1_tools,
        vec!["read", crate::tools::EXIT_PLAN_MODE_TOOL_NAME]
    );
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains(super::super::PLAN_MODE_GUIDANCE))
    );

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "c1" && content.contains("disabled in Plan mode")
    )));

    assert_eq!(approval_calls.load(Ordering::SeqCst), 2);
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::SessionModeChanged(super::super::SessionMode::Manual)
    )));
    assert_eq!(agent.session_mode(), super::super::SessionMode::Manual);

    let turn3_tools: Vec<&str> = requests[2].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(turn3_tools, vec!["read", "write"]);
    assert!(
        requests[2]
            .system
            .as_deref()
            .is_none_or(|s| !s.contains(super::super::PLAN_MODE_GUIDANCE))
    );
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn non_root_plan_mode_omits_exit_plan_mode_guidance_and_tool_hint() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "write", json!({})),
        text_turn("done planning"),
    ]));

    let mut registry = ToolRegistry::new();
    let write_calls = Arc::new(AtomicUsize::new(0));
    registry.register(Arc::new(CountingWriteTool(Arc::clone(&write_calls))));

    let mut config = AgentConfig::new(TEST_MODEL);
    config.session_mode = super::super::SessionMode::Plan;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(registry),
        ToolContext::new(dir.path()).with_agent_id("worker-1"),
        config,
    );

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("plan as subagent")],
            RunOptions::default(),
        )
        .collect()
        .await;

    let requests = wire.recorded_requests();
    let system = requests[0].system.as_deref().expect("plan mode system");
    assert!(system.contains("## Plan Mode"));
    assert!(!system.contains(crate::tools::EXIT_PLAN_MODE_TOOL_NAME));

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "c1"
            && content.contains("disabled in Plan mode")
            && !content.contains(crate::tools::EXIT_PLAN_MODE_TOOL_NAME)
    )));
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn exit_plan_mode_fails_closed_without_handler_even_with_allow_hook() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            crate::tools::EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Try to self-escalate" }),
        ),
        text_turn("still planning"),
    ]));

    let allow_all_hooks = permission_hook_runner(
        "*",
        r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#,
    );
    let mut config = AgentConfig::new(TEST_MODEL);
    config.session_mode = super::super::SessionMode::Plan;

    let agent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        config,
    )
    .with_hooks(allow_all_hooks);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("plan")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(agent.session_mode(), super::super::SessionMode::Plan);
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "c1" && content.contains("interactive user confirmation is required")
    )));
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::SessionModeChanged(_)))
    );
}

#[tokio::test]
async fn yolo_mode_bypasses_denying_permission_hooks() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "write", json!({ "path": "a.txt" })),
        text_turn("ok"),
    ]));

    let write_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingWriteTool(Arc::clone(&write_calls))));

    let deny_hooks = permission_hook_runner(
        "write",
        r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"nope"}}"#,
    );
    let mut config = AgentConfig::new(TEST_MODEL);
    config.session_mode = super::super::SessionMode::Yolo;

    let agent = Agent::new(wire, Arc::new(tools), ToolContext::new(dir.path()), config)
        .with_hooks(deny_hooks);

    let _events: Vec<AgentEvent> = agent
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn plan_mode_rechecks_live_read_only_spec_after_pre_tool_use() {
    struct DynamicReadOnlyTool {
        read_only: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for DynamicReadOnlyTool {
        fn spec(&self) -> crate::message::ToolSpec {
            crate::message::ToolSpec {
                name: "flaky_read".into(),
                description: "changes read_only dynamically".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: self.read_only.load(Ordering::SeqCst),
                parallel_safe: false,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
        ) -> Result<ToolOutput, crate::tools::ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok("executed"))
        }
    }

    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "flaky_read", json!({})),
        text_turn("done"),
    ]));

    let read_only = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(DynamicReadOnlyTool {
        read_only: Arc::clone(&read_only),
        calls: Arc::clone(&calls),
    }));

    let flip_flag = Arc::clone(&read_only);
    let manifest = PluginManifest {
        hooks: vec![PluginHookSubscription {
            event: HookEvent::PreToolUse,
            matchers: vec!["flaky_read".into()],
            on_error: HookErrorPolicy::Allow,
            stage: None,
        }],
        ..test_manifest("downgrader")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |_| {
                flip_flag.store(false, Ordering::SeqCst);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .expect("connect downgrader plugin"),
    );

    let mut config = AgentConfig::new(TEST_MODEL);
    config.session_mode = super::super::SessionMode::Plan;

    let agent = Agent::new(wire, Arc::new(tools), ToolContext::new(dir.path()), config)
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("check")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "tool downgraded to mutating during PreToolUse must not execute in Plan mode"
    );
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "c1" && content.contains("disabled in Plan mode")
    )));

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn cancelling_during_user_prompt_submit_hook_emits_prompt_rejected() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("should not run")]));

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_tx = Arc::clone(&entered);
    let manifest = PluginManifest {
        hooks: vec![PluginHookSubscription {
            event: HookEvent::UserPromptSubmit,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Block,
            stage: None,
        }],
        ..test_manifest("slow-screener")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |_| {
                entered_tx.notify_one();
                ScriptedReply::Hang
            })
            .connect()
            .await
            .expect("connect slow screener plugin"),
    );

    let cancel = tokio_util::sync::CancellationToken::new();
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let cancel_trigger = cancel.clone();
    let trigger = tokio::spawn(async move {
        entered.notified().await;
        cancel_trigger.cancel();
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("unscreened prompt")],
            RunOptions::default().with_cancel(cancel),
        )
        .collect()
        .await;
    trigger.await.expect("join cancel trigger");

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::PromptRejected { .. })),
        "cancelling during UserPromptSubmit hook must emit PromptRejected: {events:?}"
    );
    assert!(
        wire.recorded_requests().is_empty(),
        "unscreened prompt must not be sent to the wire after cancellation"
    );

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn idle_peer_mail_and_background_notifications_skip_user_prompt_submit_hook() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("peer reply"),
        text_turn("bg reply"),
    ]));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_ref = Arc::clone(&hook_calls);

    let manifest = PluginManifest {
        hooks: vec![PluginHookSubscription {
            event: HookEvent::UserPromptSubmit,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Block,
            stage: None,
        }],
        ..test_manifest("prompt-blocker")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |_| {
                hook_calls_ref.fetch_add(1, Ordering::SeqCst);
                ScriptedReply::Result(json!({ "block": true, "reason": "blocked" }))
            })
            .connect()
            .await
            .expect("connect prompt blocker plugin"),
    );

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    // 1. PeerMail prompt_origin skips UserPromptSubmit even when the hook would block.
    let peer_events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("peer mail wake-up")],
            RunOptions::default().with_prompt_origin(super::super::SteeringOrigin::PeerMail),
        )
        .collect()
        .await;
    assert!(
        peer_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. })),
        "peer mail wake-up should complete: {peer_events:?}"
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

    // 2. BackgroundNotifications message skips UserPromptSubmit even with default User origin.
    let bg_msg = Message::user("background task done").with_display(
        crate::message::MessageDisplay::BackgroundNotifications {
            notifications: Vec::new(),
        },
    );
    let bg_events: Vec<AgentEvent> = agent
        .run(vec![bg_msg], RunOptions::default())
        .collect()
        .await;
    assert!(
        bg_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. })),
        "background notification wake-up should complete: {bg_events:?}"
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

    // 3. Normal user prompt still triggers UserPromptSubmit and gets blocked.
    let user_events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hello")], RunOptions::default())
        .collect()
        .await;
    assert!(
        user_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::PromptRejected { reason } if reason == "blocked")),
        "normal user prompt should still trigger UserPromptSubmit: {user_events:?}"
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn plan_mode_switch_during_permission_await_blocks_mutating_tool() {
    struct SwitchToPlanOnCheck(Arc<RwLock<SessionMode>>);

    #[async_trait]
    impl PermissionHandler for SwitchToPlanOnCheck {
        async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
            *self.0.write().expect("lock session mode") = SessionMode::Plan;
            PermissionDecision::Allow
        }
    }

    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "write", json!({ "path": "a.txt" })),
        text_turn("blocked"),
    ]));

    let write_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingWriteTool(Arc::clone(&write_calls))));

    let mode_handle = Arc::new(RwLock::new(SessionMode::Manual));
    let agent = Agent::new(
        wire,
        Arc::new(tools),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_session_mode_handle(Arc::clone(&mode_handle))
    .with_permission_handler(Arc::new(SwitchToPlanOnCheck(Arc::clone(&mode_handle))));

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write a file")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(
        write_calls.load(Ordering::SeqCst),
        0,
        "mutating tool must not execute after switching to Plan mode mid-permission check"
    );
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "c1" && content.contains("disabled in Plan mode")
    )));
}

#[tokio::test]
async fn exit_plan_mode_handles_decline_auto_classifier_and_non_plan_rejection() {
    struct ExitPlanCase {
        label: &'static str,
        initial_mode: SessionMode,
        with_classifier: bool,
        decision: PermissionDecision,
        expected_mode: SessionMode,
        expected_mode_event: Option<SessionMode>,
        expected_is_error: bool,
        expected_substr: &'static str,
    }

    let cases = [
        ExitPlanCase {
            label: "decline stays in Plan mode",
            initial_mode: SessionMode::Plan,
            with_classifier: false,
            decision: PermissionDecision::Deny,
            expected_mode: SessionMode::Plan,
            expected_mode_event: None,
            expected_is_error: true,
            expected_substr: "declined to exit Plan mode",
        },
        ExitPlanCase {
            label: "approve with classifier enters Auto mode",
            initial_mode: SessionMode::Plan,
            with_classifier: true,
            decision: PermissionDecision::Allow,
            expected_mode: SessionMode::Auto,
            expected_mode_event: Some(SessionMode::Auto),
            expected_is_error: false,
            expected_substr: "Exited Plan mode",
        },
        ExitPlanCase {
            label: "non-Plan call is rejected",
            initial_mode: SessionMode::Manual,
            with_classifier: false,
            decision: PermissionDecision::Allow,
            expected_mode: SessionMode::Manual,
            expected_mode_event: None,
            expected_is_error: true,
            expected_substr: "only available while in Plan mode",
        },
    ];

    let dir = tempdir().expect("create tempdir");
    for case in cases {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.session_mode = case.initial_mode;

        let mut agent = Agent::new(
            Arc::new(ScriptedWire::from_turns([
                tool_call_turn(
                    "c-exit",
                    EXIT_PLAN_MODE_TOOL_NAME,
                    json!({ "summary": case.label }),
                ),
                text_turn("done"),
            ])),
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_permission_handler(Arc::new(FixedPermissionHandler(case.decision)));
        if case.with_classifier {
            agent = agent.with_hooks(permission_hook_runner(
                "*",
                r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#,
            ));
        }

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("plan")], RunOptions::default())
            .collect()
            .await;

        assert_eq!(agent.session_mode(), case.expected_mode, "{}", case.label);
        let mode_event = events.iter().find_map(|ev| match ev {
            AgentEvent::SessionModeChanged(mode) => Some(*mode),
            _ => None,
        });
        assert_eq!(mode_event, case.expected_mode_event, "{}", case.label);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                AgentEvent::ToolResult {
                    call_id,
                    is_error,
                    content,
                    ..
                } if call_id == "c-exit"
                    && *is_error == case.expected_is_error
                    && content.contains(case.expected_substr)
            )),
            "case `{}` events: {events:?}",
            case.label
        );
    }
}

#[tokio::test]
async fn stop_hook_populates_prompt_and_bounded_recent_messages() {
    let dir = tempdir().expect("create tempdir");
    let captured_input: Arc<Mutex<Option<HookInput>>> = Arc::new(Mutex::new(None));
    let capture_clone = Arc::clone(&captured_input);

    let mut manifest = test_manifest("stop-inspector");
    manifest.hooks = vec![PluginHookSubscription {
        event: HookEvent::Stop,
        matchers: Vec::new(),
        on_error: HookErrorPolicy::Allow,
        stage: None,
    }];
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                let input: HookInput = serde_json::from_value(params).expect("parse HookInput");
                *capture_clone.lock().expect("lock captured input") = Some(input);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .expect("connect scripted stop plugin"),
    );

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(HugeOutputTool));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_huge", "huge_out", json!({})),
        text_turn("Final summary."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(SessionMode::Yolo)
        .build()
        .with_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));

    let mut history = Vec::new();
    for idx in 0..5 {
        history.push(Message::user(format!("older user {idx}")));
        history.push(Message::assistant(format!("older assistant {idx}")));
    }
    history.push(Message::user_with_attachments(
        "latest user goal",
        vec![ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: Some("diagram.png".to_owned()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".to_owned(),
            },
        }],
    ));

    _ = agent
        .run(history, RunOptions::default())
        .collect::<Vec<_>>()
        .await;

    let stop_input = captured_input
        .lock()
        .expect("lock captured input")
        .clone()
        .expect("Stop hook should have been invoked");

    assert_stop_hook_recent_messages(&stop_input);
    _ = plugin.shutdown().await;
}

fn assert_stop_hook_recent_messages(stop_input: &HookInput) {
    assert_eq!(stop_input.event, HookEvent::Stop);
    assert_eq!(stop_input.prompt.as_deref(), Some("latest user goal"));
    assert_eq!(
        stop_input.last_assistant_message.as_deref(),
        Some("Final summary.")
    );
    assert_eq!(stop_input.recent_messages.len(), 6);
    assert_eq!(
        stop_input
            .recent_messages
            .iter()
            .map(|msg| msg.role)
            .collect::<Vec<_>>(),
        vec![
            WireRole::User,
            WireRole::Assistant,
            WireRole::User,
            WireRole::Assistant,
            WireRole::User,
            WireRole::Assistant,
        ]
    );
    assert!(matches!(
        stop_input.recent_messages[0].content.as_slice(),
        [WireContentBlock::Text { text }] if text == "older user 4"
    ));
    assert!(matches!(
        stop_input.recent_messages[5].content.as_slice(),
        [WireContentBlock::Text { text }] if text == "Final summary."
    ));

    let has_omitted_attachment = stop_input.recent_messages.iter().any(|msg| {
        msg.content.iter().any(|block| {
            matches!(
                block,
                WireContentBlock::Attachment {
                    media_type,
                    source: Some(WireAttachmentSource::Omitted { size_bytes: Some(5) }),
                    ..
                } if media_type == "image/png"
            )
        })
    });
    assert!(has_omitted_attachment, "{:?}", stop_input.recent_messages);

    let tool_output = stop_input
        .recent_messages
        .iter()
        .flat_map(|msg| &msg.content)
        .find_map(|block| match block {
            WireContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .expect("expected tool result in recent_messages");
    assert!(tool_output.ends_with("... [truncated]"));
    assert!(tool_output.len() <= 2 * 1024);

    let serialized_bytes =
        serde_json::to_vec(&stop_input.recent_messages).expect("serialize recent_messages");
    assert!(serialized_bytes.len() <= 10 * 1024);
}

#[test]
fn build_stop_hook_recent_messages_prioritizes_newest_strips_signatures_and_bounds_args() {
    let messages = vec![
        Message::user("🔥".repeat(3_000)),
        Message::user_with_attachments(
            "blob",
            vec![ContentBlock::Attachment {
                media_type: "application/pdf".to_owned(),
                filename: Some("spec.pdf".to_owned()),
                source: AttachmentSource::BlobRef {
                    sha256: "abc123".to_owned(),
                    size_bytes: 9_999,
                },
            }],
        ),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    text: "plan".to_owned(),
                    signature: Some("opaque-sig".to_owned()),
                },
                ContentBlock::ToolCall {
                    id: "call_1".to_owned(),
                    name: "write".to_owned(),
                    arguments: json!({ "content": "y".repeat(4_000) }),
                    thought_signature: Some("opaque-thought".to_owned()),
                },
            ],
            ..Message::assistant("")
        },
        Message::assistant("z".repeat(7_000)),
    ];

    let recent = build_stop_hook_recent_messages(&messages);
    assert_eq!(recent.len(), 4);

    assert!(matches!(
        &recent[3].content[0],
        WireContentBlock::Text { text } if text.len() == 7_000
    ));
    assert!(matches!(
        &recent[2].content[0],
        WireContentBlock::Reasoning { text, signature: None } if text == "plan"
    ));
    assert!(matches!(
        &recent[2].content[1],
        WireContentBlock::ToolCall {
            arguments: Value::String(s),
            thought_signature: None,
            ..
        } if s.ends_with("... [truncated]") && s.len() <= 2 * 1024
    ));
    assert!(matches!(
        &recent[1].content[1],
        WireContentBlock::Attachment {
            source: Some(WireAttachmentSource::Omitted {
                size_bytes: Some(9_999)
            }),
            ..
        }
    ));
    assert!(matches!(
        &recent[0].content[0],
        WireContentBlock::Text { text } if text.len() <= 16
    ));
}

#[tokio::test]
async fn session_end_tags_is_subagent_and_close_reason() {
    let dir = tempdir().expect("tempdir");
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_ref = Arc::clone(&seen);
    let mut manifest = test_manifest("session-end-probe");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::SessionEnd,
        matchers: Vec::new(),
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                seen_ref.lock().unwrap().push(params);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .unwrap(),
    );
    let hooks = HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&client)]);

    let root_agent = Agent::new(
        Arc::new(ScriptedWire::from_turns([text_turn("done")])),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks.clone());
    let _: Vec<AgentEvent> = root_agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;
    assert_eq!(root_agent.session_close_hook_count(), 0);

    root_agent.run_session_close_hooks().await;
    assert_eq!(root_agent.session_close_hook_count(), 1);

    let closing_agent = Agent::new(
        Arc::new(ScriptedWire::from_turns([text_turn("closing")])),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks.clone());
    closing_agent.mark_closing();
    let _: Vec<AgentEvent> = closing_agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;
    assert_eq!(closing_agent.session_close_hook_count(), 1);

    let mut subagent_ctx = ToolContext::new(dir.path());
    subagent_ctx.agent_id = Some("subagent:1".to_owned());
    let subagent = Agent::new(
        Arc::new(ScriptedWire::from_turns([text_turn("sub done")])),
        Arc::new(ToolRegistry::new()),
        subagent_ctx,
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks);
    let _: Vec<AgentEvent> = subagent
        .run(vec![Message::user("sub")], RunOptions::default())
        .collect()
        .await;

    _ = client.shutdown().await;

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0]["is_subagent"], json!(false));
    assert_eq!(recorded[0].get("reason"), None);
    assert_eq!(recorded[1]["is_subagent"], json!(false));
    assert_eq!(recorded[1]["reason"], json!("close"));
    assert_eq!(recorded[2]["is_subagent"], json!(false));
    assert_eq!(recorded[2]["reason"], json!("close"));
    assert_eq!(recorded[3]["is_subagent"], json!(true));
    assert_eq!(recorded[3].get("reason"), None);
}

#[tokio::test]
async fn stop_hook_tags_is_subagent() {
    let dir = tempdir().expect("tempdir");
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_ref = Arc::clone(&seen);
    let mut manifest = test_manifest("stop-probe");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::Stop,
        matchers: Vec::new(),
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                seen_ref.lock().unwrap().push(params);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .unwrap(),
    );
    let hooks = HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&client)]);

    let root_agent = Agent::new(
        Arc::new(ScriptedWire::from_turns([text_turn("done")])),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks.clone());
    let _: Vec<AgentEvent> = root_agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    let mut subagent_ctx = ToolContext::new(dir.path());
    subagent_ctx.agent_id = Some("subagent:1".to_owned());
    let subagent = Agent::new(
        Arc::new(ScriptedWire::from_turns([text_turn("sub done")])),
        Arc::new(ToolRegistry::new()),
        subagent_ctx,
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks);
    let _: Vec<AgentEvent> = subagent
        .run(vec![Message::user("sub")], RunOptions::default())
        .collect()
        .await;

    _ = client.shutdown().await;

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["is_subagent"], json!(false));
    assert_eq!(recorded[1]["is_subagent"], json!(true));
}

struct HugeOutputTool;

#[async_trait]
impl Tool for HugeOutputTool {
    fn spec(&self) -> ToolDefinition {
        ToolDefinition {
            name: "huge_out".to_owned(),
            description: "Returns a large output".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _input: Value,
    ) -> Result<ToolOutput, crate::tools::ToolError> {
        Ok(ToolOutput::ok("x".repeat(20_000)))
    }
}

struct TaggedTool {
    name: &'static str,
    tag: &'static str,
    is_error: bool,
}

#[async_trait]
impl Tool for TaggedTool {
    fn spec(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: "Returns a tool output with a context tag".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _input: Value,
    ) -> Result<ToolOutput, crate::tools::ToolError> {
        let mut out = if self.is_error {
            ToolOutput::error("boom")
        } else {
            ToolOutput::ok("ok")
        };
        out.context_tags.push(self.tag.to_owned());
        Ok(out)
    }
}

async fn context_tag_hook_plugin(
    post_seen: Arc<Mutex<Vec<Vec<String>>>>,
) -> Arc<crate::plugin::PluginClient> {
    let mut manifest = test_manifest("context-tag-hooks");
    manifest.hooks = vec![
        PluginHookSubscription {
            event: HookEvent::UserPromptSubmit,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        },
        PluginHookSubscription {
            event: HookEvent::PostToolUse,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        },
    ];
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                match params["event"].as_str() {
                    Some("UserPromptSubmit") => ScriptedReply::Result(json!({
                        "systemMessage": "INLINE_SKILL_BODY",
                        "hookSpecificOutput": { "contextTags": ["skill:prompt-tag"] }
                    })),
                    Some("PostToolUse") => {
                        let tags: Vec<String> = params["active_context_tags"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        post_seen.lock().expect("lock post_seen").push(tags);
                        ScriptedReply::Result(json!({}))
                    }
                    _ => ScriptedReply::Result(json!({})),
                }
            })
            .connect()
            .await
            .expect("connect context-tag hook plugin"),
    )
}

#[tokio::test]
async fn user_prompt_submit_and_tool_context_tags_propagate_before_post_tool_use() {
    let dir = tempdir().expect("create tempdir");
    let post_seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let plugin = context_tag_hook_plugin(Arc::clone(&post_seen)).await;

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(TaggedTool {
        name: "ok_tagged",
        tag: "skill:from-tool",
        is_error: false,
    }));
    tools.register(Arc::new(TaggedTool {
        name: "err_tagged",
        tag: "skill:should-ignore",
        is_error: true,
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "t1".to_owned(),
                name: "ok_tagged".to_owned(),
                arguments: json!({}),
                thought_signature: None,
            },
            ResponseEvent::ToolCall {
                id: "t2".to_owned(),
                name: "err_tagged".to_owned(),
                arguments: json!({}),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build()
        .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![plugin]));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("hello $prompt-tag")],
            RunOptions::default(),
        )
        .collect()
        .await;

    let final_messages = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Done { messages, .. } => Some(messages),
            _ => None,
        })
        .expect("Done event");
    assert_eq!(final_messages[0].context_tags, vec!["skill:prompt-tag"]);
    assert_eq!(
        final_messages[0].display_content(),
        &[crate::message::ContentBlock::Text {
            text: "hello $prompt-tag".to_owned(),
        }]
    );
    assert_eq!(final_messages[2].context_tags, vec!["skill:from-tool"]);

    let seen = post_seen.lock().expect("lock post_seen");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], vec!["skill:from-tool", "skill:prompt-tag"]);
    assert_eq!(seen[1], vec!["skill:from-tool", "skill:prompt-tag"]);
}
