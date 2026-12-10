use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::json;
use tempfile::tempdir;

use super::super::{AgentEvent, AgentStopReason, RunOptions};
use super::{FixedPermissionHandler, GatedStreamWire, sh_hook, stub_file_tools_registry};
use crate::client::{ResponseEvent, StopReason, Wire};
use crate::hooks::{HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message};
use crate::test_support::{AgentTestBuilder, ScriptedWire, text_turn, tool_call_turn};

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

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::SessionStart,
            None,
            format!(
                "echo SessionStart >> '{}'; printf '%s' '{}'",
                log_file.display(),
                json!({ "systemMessage": "session-ctx" }),
            ),
        ),
        sh_hook(
            HookEvent::UserPromptSubmit,
            None,
            format!(
                "echo UserPromptSubmit >> '{}'; printf '%s' '{}'",
                log_file.display(),
                json!({ "hookSpecificOutput": { "additionalContext": "prompt-ctx" } }),
            ),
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
            format!("echo TurnEnd >> '{}'", log_file.display()),
        ),
        sh_hook(
            HookEvent::SessionEnd,
            None,
            format!("echo SessionEnd >> '{}'", log_file.display()),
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

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::PreToolUse,
            Some("write"),
            r#"printf '%s' '{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}'"#,
        ),
        sh_hook(
            HookEvent::PostToolUse,
            Some("write"),
            format!("cat > '{}'", post_marker.display()),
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

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::PreToolUse,
            Some("write"),
            "printf 'writes disabled\\n' >&2; exit 2",
        ),
        sh_hook(
            HookEvent::Stop,
            None,
            format!("printf 'stopped' > '{}'", stop_marker.display()),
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

    let mut block_prompt = sh_hook(
        HookEvent::UserPromptSubmit,
        None,
        "printf 'disallowed prompt\\n' >&2; exit 1",
    );
    block_prompt.on_error = HookErrorPolicy::Block;
    let hooks = HookRunner::new(vec![
        block_prompt,
        sh_hook(
            HookEvent::SessionEnd,
            None,
            format!("printf 'ended' > '{}'", end_marker.display()),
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
    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::SessionEnd,
        None,
        format!("echo SessionEnd >> '{}'", log_file.display()),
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

fn permission_hook_runner(matcher: &str, script: &str) -> HookRunner {
    HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some(matcher),
        script,
    )])
}

fn single_read_tool_wire() -> Arc<dyn Wire> {
    Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "note.txt" })),
        text_turn("ok"),
    ]))
}
