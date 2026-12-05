use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::json;
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent, AgentStopReason};
use super::{FixedPermissionHandler, GatedStreamWire, sh_hook};
use crate::client::{ResponseEvent, StopReason, Wire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message};
use crate::test_support::ScriptedWire;
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn pre_tool_use_hook_blocks_tool_and_stop_hook_fires() {
    let dir = tempdir().expect("create tempdir");
    let stop_marker = dir.path().join("stop.txt");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_blocked".into(),
                name: "write".into(),
                arguments: json!({ "path": "forbidden.txt", "content": "nope\n" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Understood.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("write".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'writes disabled\\n' >&2; exit 2".into(),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        },
        HookConfig {
            event: HookEvent::Stop,
            matcher: None,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("printf 'stopped' > '{}'", stop_marker.display()),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        },
    ]);

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("gemini-4-hydrogen"),
    )
    .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;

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
async fn pre_tool_use_updates_input_and_post_tool_use_fires() {
    let dir = tempdir().expect("create tempdir");
    let post_marker = dir.path().join("post.txt");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_rewrite".into(),
                name: "write".into(),
                arguments: json!({ "path": "orig.txt", "content": "orig\n" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("write".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"printf '%s' '{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}'"#.into(),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        },
        HookConfig {
            event: HookEvent::PostToolUse,
            matcher: Some("write".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("cat > '{}'", post_marker.display()),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        },
    ]);

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("gpt-6.2"),
    )
    .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;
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
async fn lifecycle_hooks_fire_and_inject_context() {
    let dir = tempdir().expect("create tempdir");
    let log_file = dir.path().join("events.log");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_ctx".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hi\n" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("All set.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let hooks = HookRunner::new(vec![
        sh_hook(
            HookEvent::SessionStart,
            None,
            format!(
                r#"echo SessionStart >> '{}'; printf '%s' '{{"systemMessage":"session-ctx"}}'"#,
                log_file.display()
            ),
        ),
        sh_hook(
            HookEvent::UserPromptSubmit,
            None,
            format!(
                r#"echo UserPromptSubmit >> '{}'; printf '%s' '{{"hookSpecificOutput":{{"additionalContext":"prompt-ctx"}}}}'"#,
                log_file.display()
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

    let mut cfg = AgentConfig::new("claude-sonnet-5-5");
    cfg.system = Some("base-system".into());
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        cfg,
    )
    .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("write note")]).collect().await;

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
async fn user_prompt_submit_blocks_run_and_fires_session_end() {
    let dir = tempdir().expect("create tempdir");
    let end_marker = dir.path().join("ended.txt");
    let wire = Arc::new(ScriptedWire::new(Vec::new()));

    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::UserPromptSubmit,
            matcher: None,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'disallowed prompt\\n' >&2; exit 1".into(),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::Block,
        },
        HookConfig {
            event: HookEvent::SessionEnd,
            matcher: None,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("printf 'ended' > '{}'", end_marker.display()),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        },
    ]);

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("gemini-4-hydrogen"),
    )
    .with_hooks(hooks);

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("secret")]).collect().await;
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

fn permission_hook_runner(matcher: &str, script: &str) -> HookRunner {
    HookRunner::new(vec![HookConfig {
        event: HookEvent::PermissionRequest,
        matcher: Some(matcher.into()),
        command: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }])
}

fn single_read_tool_wire() -> Arc<dyn Wire> {
    Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({ "path": "note.txt" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("ok".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]))
}

#[tokio::test]
async fn permission_request_hook_and_fallback_handler_gate_tool_calls() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("note.txt"), "hello").expect("write note");
    let registry = Arc::new(ToolRegistry::with_defaults());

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
        let mut agent = Agent::new(
            single_read_tool_wire(),
            Arc::clone(&registry),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );
        if let Some((matcher, script)) = hook {
            agent = agent.with_hooks(permission_hook_runner(matcher, script));
        }
        if let Some(decision) = handler {
            agent = agent.with_permission_handler(Arc::new(FixedPermissionHandler(decision)));
        }

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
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
    let compact_hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::PreCompact,
        matcher: None,
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"printf '{"systemMessage":"Keep error traces."}'"#.into(),
        ],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);
    let agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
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
    let agent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_hooks(hooks);

    let cancel = super::super::CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        first_chunk_sent.notified().await;
        cancel_clone.cancel();
    });

    let events: Vec<AgentEvent> = agent
        .run_with_cancel(vec![Message::user("hi")], cancel)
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
