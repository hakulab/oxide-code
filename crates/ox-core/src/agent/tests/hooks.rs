use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt as _;
use indoc::formatdoc;
use serde_json::json;
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent, AgentStopReason, RunOptions};
use super::{FixedPermissionHandler, GatedStreamWire, sh_hook, stub_file_tools_registry};
use crate::client::{ResponseEvent, StopReason, Wire};
use crate::hooks::{HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message, Role};
use crate::test_support::{AgentTestBuilder, ScriptedWire, events_turn, text_turn, tool_call_turn};
use crate::tools::{ToolContext, ToolRegistry};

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

    let log_path = log_file.display();
    let session_payload = json!({ "systemMessage": "session-ctx" });
    let prompt_payload = json!({ "hookSpecificOutput": { "additionalContext": "prompt-ctx" } });

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::SessionStart,
            None,
            formatdoc! {"
                echo SessionStart >> '{log_path}'
                printf '%s' '{session_payload}'
            "},
        ),
        sh_hook(
            HookEvent::UserPromptSubmit,
            None,
            formatdoc! {"
                echo UserPromptSubmit >> '{log_path}'
                printf '%s' '{prompt_payload}'
            "},
        ),
        sh_hook(
            HookEvent::PreToolUse,
            Some("wri*"),
            r#"printf '%s' '{"systemMessage":"pre-ctx"}'"#,
        ),
        sh_hook(
            HookEvent::PostToolUse,
            Some("wri*"),
            r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"post-ctx"}}'"#,
        ),
        sh_hook(
            HookEvent::TurnEnd,
            None,
            format!("echo TurnEnd >> '{log_path}'"),
        ),
        sh_hook(
            HookEvent::SessionEnd,
            None,
            format!("echo SessionEnd >> '{log_path}'"),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .system("base-system")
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

    let post_marker_path = post_marker.display();
    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::PreToolUse,
            Some("write"),
            r#"printf '%s' '{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}'"#,
        ),
        sh_hook(
            HookEvent::PostToolUse,
            Some("write"),
            format!("cat > '{post_marker_path}'"),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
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

    let post_marker_path = post_marker.display();
    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PostToolUse,
        Some("write"),
        format!("cat > '{post_marker_path}'"),
    )]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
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

    let stop_marker_path = stop_marker.display();
    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::PreToolUse,
            Some("write"),
            r"printf 'writes disabled\n' >&2; exit 2",
        ),
        sh_hook(
            HookEvent::Stop,
            None,
            format!("printf 'stopped' > '{stop_marker_path}'"),
        ),
    ]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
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
        "stopped"
    );
}

#[tokio::test]
async fn user_prompt_submit_blocks_run_and_fires_session_end() {
    let dir = tempdir().expect("create tempdir");
    let end_marker = dir.path().join("ended.txt");
    let wire = Arc::new(ScriptedWire::empty());

    let end_marker_path = end_marker.display();
    let mut block_prompt = sh_hook(
        HookEvent::UserPromptSubmit,
        None,
        r"printf 'disallowed prompt\n' >&2; exit 1",
    );
    block_prompt.on_error = HookErrorPolicy::Block;
    let hooks = HookRunner::new(vec![
        block_prompt,
        sh_hook(
            HookEvent::SessionEnd,
            None,
            format!("printf 'ended' > '{end_marker_path}'"),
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
        AgentEvent::Error(msg) if msg.contains("Blocked by hook:") && msg.contains("disallowed prompt")
    ));
    assert_eq!(wire.recorded_requests().len(), 0);
    assert_eq!(
        std::fs::read_to_string(&end_marker).expect("read end marker"),
        "ended"
    );
}

#[tokio::test]
async fn permission_request_hook_and_fallback_handler_gate_tool_calls() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("note.txt"), "hello").expect("write note");
    let registry = Arc::new(stub_file_tools_registry());

    let allow = r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#;
    let deny = r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"disallowed"}}'"#;
    let ask = r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"check"}}'"#;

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
        if let Some((matcher, script)) = hook {
            agent = agent.with_hooks(permission_hook_runner(matcher, script));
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
    let compact_hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PreCompact,
        None,
        r#"printf '{"systemMessage":"Keep error traces."}'"#,
    )]);
    let agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_hooks(compact_hooks);
    assert_eq!(
        agent
            .run_pre_compact_hooks(crate::compaction::CompactionTrigger::Manual, None)
            .await
            .as_deref(),
        Some("Keep error traces.")
    );
}

#[tokio::test]
async fn run_with_cancel_aborts_in_flight_stream_and_fires_session_end_hook() {
    let dir = tempdir().expect("create tempdir");
    let log_file = dir.path().join("hooks.log");
    let log_path = log_file.display();
    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::SessionEnd,
        None,
        format!("echo SessionEnd >> '{log_path}'"),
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

    let payloads_path = payloads_file.display();
    let end_log_path = end_log.display();
    let stop_script = formatdoc! {r#"
        payload=$(cat)
        printf '%s\n' "$payload" >> '{payloads_path}'
        case "$payload" in
            *'"stop_block_count":0'*)
                printf 'run cargo test before stopping\n' >&2
                exit 2
                ;;
            *)
                exit 0
                ;;
        esac
    "#};
    let hooks = HookRunner::new(vec![
        sh_hook(HookEvent::Stop, None, stop_script),
        sh_hook(
            HookEvent::SessionEnd,
            None,
            formatdoc! {r"
                cat >> '{end_log_path}'
                printf '\n' >> '{end_log_path}'
            "},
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
        let end_log_path = end_log.display();
        let hooks = HookRunner::new(vec![
            sh_hook(
                HookEvent::Stop,
                None,
                r"printf 'still incomplete\n' >&2; exit 2",
            ),
            sh_hook(
                HookEvent::SessionEnd,
                None,
                format!("echo end >> '{end_log_path}'"),
            ),
        ]);
        let turns_script: Vec<_> = (0..=expected_turns)
            .map(|idx| text_turn(format!("attempt {idx}")))
            .collect();
        let wire = Arc::new(ScriptedWire::from_turns(turns_script));
        let mut config = AgentConfig::new(crate::test_support::TEST_MODEL);
        config.max_turns = max_turns;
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
    let log_path = log_file.display();
    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PromptWait,
        None,
        format!("echo PromptWait >> '{log_path}'"),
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
    let perm_marker_path = perm_hook_marker.display();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::new(AtomicUsize::new(0));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingWriteTool(Arc::clone(&tool_calls))));

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::PreToolUse,
            Some("write"),
            r"printf 'blocked by pre-hook\n' >&2; exit 2",
        ),
        sh_hook(
            HookEvent::PermissionRequest,
            Some("write"),
            format!(
                r#"echo ran > '{perm_marker_path}'; printf '{{"hookSpecificOutput":{{"permissionDecision":"ask"}}}}\n'"#
            ),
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
    use std::sync::Mutex;

    use crate::plugin::{PluginHookSubscription, ToolDefinition, register_plugin_tools};
    use crate::test_support::{ScriptedPlugin, ScriptedReply, TEST_MODEL, test_manifest};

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
            display_arg: None,
        });
        manifest.hooks.extend([
            PluginHookSubscription {
                event: HookEvent::SessionStart,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
            },
            PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
            },
            PluginHookSubscription {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
            },
            PluginHookSubscription {
                event: HookEvent::SessionEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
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
    async fn check(
        &self,
        _tool_name: &str,
        _arguments: &serde_json::Value,
        _reason: Option<&str>,
    ) -> PermissionDecision {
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

fn permission_hook_runner(matcher: &str, script: &str) -> HookRunner {
    HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some(matcher),
        script,
    )])
}

fn read_jsonl_hook_inputs(path: &std::path::Path) -> Vec<crate::hooks::HookInput> {
    std::fs::read_to_string(path)
        .expect("read hook payload log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse hook payload"))
        .collect()
}
