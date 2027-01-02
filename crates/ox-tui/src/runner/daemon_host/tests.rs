mod pump;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt as _;
use ox_core::agent::{AgentEvent, SteeringMessage, SteeringMode, SteeringOrigin};
use ox_core::client::ReasoningEffort;
use ox_core::compaction::CompactionTrigger;
use ox_core::message::{ContentBlock, Message};
use ox_core::permissions::{PermissionCacheTarget, SessionMode};
use ox_core::session::SessionSummary;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateState};
use ox_core::test_support::TEST_MODEL;
use ox_daemon::DaemonSessionInfo;
use ox_jsonrpc::Request as RpcRequest;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use super::DaemonHostEvent;
use super::translate::{
    TranslatedSessionUpdate, build_permission_request_from_rpc, translate_session_update,
};
use crate::app::{App, AppAction, ResumeState, SessionTarget, ToolCallStatus, TranscriptEntry};
use crate::input::command::{DaemonCommandSpec, PluginCommandTarget};
use crate::permissions::PendingPermissionRequest;
use crate::runner::actions::apply_compact_outcome;
use crate::runner::events::{apply_daemon_host_event, handle_daemon_select};
use crate::runner::host::CompactPrepared;
use crate::runner::tests::TestHost;
use crate::runner::{CompactOutcome, LoopContext, LoopControl, LoopState, handle_app_action};

#[test]
fn translate_session_update_handles_chunks_and_tools() {
    let translated = translate_session_update(&json!({
        "sessionId": "s1",
        "_meta": { "seq": 7 },
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "hello" }
        }
    }));
    assert_eq!(
        translated,
        agent_update(AgentEvent::TextDelta("hello".to_owned()))
    );

    let cases = [
        (
            "thought_chunk",
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "hmm" } }),
            agent_update(AgentEvent::ThinkingDelta("hmm".to_owned())),
        ),
        (
            "user_chunk",
            json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "hi there" } }),
            TranslatedSessionUpdate::UserMessageChunk {
                session_id: "s1".to_owned(),
                block: ContentBlock::Text {
                    text: "hi there".to_owned(),
                    citations: Vec::new(),
                },
                display: None,
                append: false,
            },
        ),
        (
            "tool_call",
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "c1",
                "name": "read",
                "title": "read: Cargo.toml",
                "rawInput": { "path": "Cargo.toml" }
            }),
            agent_update(AgentEvent::ToolCallStart {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "Cargo.toml" }),
                summary: Some("Cargo.toml".to_owned()),
            }),
        ),
        (
            "tool_completed",
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c1",
                "title": "read: Cargo.toml",
                "status": "completed",
                "rawOutput": "ok"
            }),
            agent_update(AgentEvent::ToolResult {
                call_id: "c1".to_owned(),
                name: "read".to_owned(),
                content: "ok".to_owned(),
                is_error: false,
                display: None,
            }),
        ),
        (
            "tool_progress",
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c2",
                "title": "bash: cargo build (compiling)",
                "status": "in_progress"
            }),
            agent_update(AgentEvent::ToolProgress {
                call_id: "c2".to_owned(),
                name: "bash".to_owned(),
                detail: "compiling".to_owned(),
            }),
        ),
    ];
    for (label, update, expected) in cases {
        assert_eq!(translate_update(&update), expected, "case `{label}`");
    }
}

#[test]
fn translate_session_update_handles_tool_diffs_and_steering() {
    let failed_diff = translate_update(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "c3",
        "title": "edit",
        "status": "failed",
        "content": [
            { "type": "content", "content": { "type": "text", "text": "line 1" } },
            { "type": "diff", "path": "a.rs", "oldText": "old", "newText": "new" }
        ]
    }));
    match failed_diff {
        TranslatedSessionUpdate::Agent {
            event:
                AgentEvent::ToolResult {
                    is_error,
                    content,
                    display,
                    ..
                },
            ..
        } => {
            assert!(is_error);
            assert_eq!(content, "line 1");
            assert!(display.is_some());
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }

    let steer = translate_update(&json!({
        "sessionUpdate": "steering_injected",
        "mode": "interrupt",
        "content": [{ "type": "text", "text": "stop now" }]
    }));
    assert!(matches!(
        steer,
        TranslatedSessionUpdate::Agent {
            event: AgentEvent::SteeringInjected {
                mode: ox_core::agent::SteeringMode::Interrupt,
                ..
            },
            ..
        }
    ));
}

#[test]
fn translate_session_update_handles_usage_compaction_and_notices() {
    let cases = [
        (
            "usage",
            json!({
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 200_000,
                "cost": { "amount": 0.0125, "currency": "USD" }
            }),
            TranslatedSessionUpdate::UsageUpdate {
                session_id: "s1".to_owned(),
                used_tokens: 1200,
                context_window: Some(200_000),
                cost_micros: Some(12_500),
            },
        ),
        (
            "compaction_completed",
            json!({
                "sessionUpdate": "compaction_update",
                "status": "completed",
                "beforeMessages": 20,
                "afterMessages": 4,
                "summaryChars": 500,
                "trigger": "manual"
            }),
            agent_update(AgentEvent::Compacted {
                before_messages: 20,
                after_messages: 4,
                summary_chars: 500,
                trigger: CompactionTrigger::Manual,
                messages: Vec::new(),
            }),
        ),
        (
            "compaction_in_progress",
            json!({ "sessionUpdate": "compaction_update", "status": "in_progress", "attempt": 2, "maxAttempts": 3 }),
            agent_update(AgentEvent::Compacting {
                attempt: 2,
                max_attempts: 3,
            }),
        ),
        (
            "compaction_failed",
            json!({ "sessionUpdate": "compaction_update", "status": "failed", "error": "oom", "attempts": 2 }),
            agent_update(AgentEvent::CompactionFailed {
                error: "oom".to_owned(),
                attempts: 2,
            }),
        ),
        (
            "notice_warning",
            json!({ "sessionUpdate": "notice", "level": "warning", "message": "hook blocked" }),
            notice_update(None, "warning", Some("hook blocked"), None),
        ),
        (
            "notice_keyed_accent",
            json!({
                "sessionUpdate": "notice",
                "key": "plugin.notice.goal.active",
                "level": "accent",
                "message": "Goal loop running",
                "startedAtMs": 1_700_000_000_000_i64
            }),
            notice_update(
                Some("plugin.notice.goal.active"),
                "accent",
                Some("Goal loop running"),
                Some(1_700_000_000_000_i64),
            ),
        ),
        (
            "notice_cleared",
            json!({ "sessionUpdate": "notice", "key": "plugin.notice.goal.active", "level": "accent" }),
            notice_update(Some("plugin.notice.goal.active"), "accent", None, None),
        ),
        (
            "unknown_kind",
            json!({ "sessionUpdate": "unknown_kind" }),
            TranslatedSessionUpdate::Ignored,
        ),
        (
            "empty_notice",
            json!({ "sessionUpdate": "notice", "level": "info", "message": "" }),
            TranslatedSessionUpdate::Ignored,
        ),
    ];
    for (label, update, expected) in cases {
        assert_eq!(translate_update(&update), expected, "case `{label}`");
    }

    assert_eq!(
        translate_session_update(&json!({ "sessionId": "s1" })),
        TranslatedSessionUpdate::Ignored
    );
}

#[test]
fn translate_session_update_routes_btw_mode_config_and_rewind() {
    let btw = translate_session_update(&json!({
        "sessionId": "s1",
        "_meta": { "seq": 10, "btwId": "btw-1" },
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "quick answer" }
        }
    }));
    assert_eq!(
        btw,
        TranslatedSessionUpdate::Btw {
            btw_id: "btw-1".to_owned(),
            event: AgentEvent::TextDelta("quick answer".to_owned()),
        }
    );

    let btw_thought = translate_session_update(&json!({
        "sessionId": "s1",
        "_meta": { "btwId": "btw-2" },
        "update": { "sessionUpdate": "agent_thought_chunk", "content": "thinking" }
    }));
    assert_eq!(
        btw_thought,
        TranslatedSessionUpdate::Btw {
            btw_id: "btw-2".to_owned(),
            event: AgentEvent::ThinkingDelta("thinking".to_owned()),
        }
    );

    let cases = [
        (
            "mode",
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
            TranslatedSessionUpdate::ModeUpdated {
                session_id: "s1".to_owned(),
                mode: SessionMode::Plan,
            },
        ),
        (
            "config_options",
            json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    {
                        "id": "model",
                        "currentValue": "test-model",
                        "options": [
                            { "value": "test-model", "name": "test-model", "description": "Default" }
                        ]
                    },
                    { "id": "thought_level", "currentValue": "high" },
                    { "id": "mode", "currentValue": "yolo" }
                ]
            }),
            TranslatedSessionUpdate::ConfigOptionsUpdated {
                session_id: "s1".to_owned(),
                update: super::DaemonConfigUpdate {
                    model: Some("test-model".to_owned()),
                    model_display_name: None,
                    context_window: None,
                    model_options: vec![crate::app::DaemonModelOption {
                        value: "test-model".to_owned(),
                        name: "test-model".to_owned(),
                        description: Some("Default".to_owned()),
                        display_name: None,
                    }],
                    effort: super::EffortUpdate::Set(ReasoningEffort::High),
                    max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                    mode: Some(SessionMode::Yolo),
                    has_permission_classifier: None,
                },
            },
        ),
        (
            "rewind",
            json!({ "sessionUpdate": "session_rewound", "turnIndex": 2, "filesOnly": false }),
            TranslatedSessionUpdate::SessionRewound {
                session_id: "s1".to_owned(),
                turn_index: 2,
                files_only: false,
            },
        ),
    ];
    for (label, update, expected) in cases {
        assert_eq!(translate_update(&update), expected, "case `{label}`");
    }
}

#[test]
fn translate_config_option_update_clears_effort_on_default_or_absent_thought_level() {
    assert_eq!(
        translate_update(&json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [
                { "id": "model", "currentValue": "test-model" },
                { "id": "thought_level", "currentValue": "default" }
            ]
        })),
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                model: Some("test-model".to_owned()),
                model_display_name: None,
                context_window: None,
                model_options: Vec::new(),
                effort: super::EffortUpdate::Clear,
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                mode: None,
                has_permission_classifier: None,
            },
        }
    );
    assert_eq!(
        translate_update(&json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [
                { "id": "model", "currentValue": "test-model" }
            ]
        })),
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                model: Some("test-model".to_owned()),
                model_display_name: None,
                context_window: None,
                model_options: Vec::new(),
                effort: super::EffortUpdate::Clear,
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                mode: None,
                has_permission_classifier: None,
            },
        }
    );
    assert_eq!(
        translate_update(&json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [
                { "id": "mode", "currentValue": "plan" }
            ]
        })),
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                model: None,
                model_display_name: None,
                context_window: None,
                model_options: Vec::new(),
                effort: super::EffortUpdate::Unchanged,
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                mode: Some(SessionMode::Plan),
                has_permission_classifier: None,
            },
        }
    );
}

#[test]
fn parse_config_options_decodes_model_meta_and_option_display_names() {
    let translated = translate_update(&json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [
            {
                "id": "model",
                "currentValue": "primary",
                "_meta": {
                    "displayName": "  Primary Pretty  ",
                    "contextWindow": 200_000
                },
                "options": [
                    {
                        "value": "primary",
                        "name": "primary",
                        "description": "test-model (openai)",
                        "_meta": { "displayName": "Primary Pretty" }
                    },
                    {
                        "value": "fallback-name",
                        "name": "Friendly Fallback"
                    },
                    {
                        "value": "raw-only",
                        "name": "raw-only"
                    }
                ]
            }
        ]
    }));

    assert_eq!(
        translated,
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                model: Some("primary".to_owned()),
                model_display_name: Some("Primary Pretty".to_owned()),
                context_window: Some(200_000),
                model_options: vec![
                    crate::app::DaemonModelOption {
                        value: "primary".to_owned(),
                        name: "primary".to_owned(),
                        description: Some("test-model (openai)".to_owned()),
                        display_name: Some("Primary Pretty".to_owned()),
                    },
                    crate::app::DaemonModelOption {
                        value: "fallback-name".to_owned(),
                        name: "Friendly Fallback".to_owned(),
                        description: None,
                        display_name: Some("Friendly Fallback".to_owned()),
                    },
                    crate::app::DaemonModelOption {
                        value: "raw-only".to_owned(),
                        name: "raw-only".to_owned(),
                        description: None,
                        display_name: None,
                    },
                ],
                effort: super::EffortUpdate::Clear,
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                mode: None,
                has_permission_classifier: None,
            },
        }
    );

    let zero_window = translate_update(&json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [
            {
                "id": "model",
                "currentValue": "raw-only",
                "_meta": {
                    "displayName": "   ",
                    "contextWindow": 0
                }
            }
        ]
    }));
    assert_eq!(
        zero_window,
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                model: Some("raw-only".to_owned()),
                model_display_name: None,
                context_window: None,
                model_options: Vec::new(),
                effort: super::EffortUpdate::Clear,
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                mode: None,
                has_permission_classifier: None,
            },
        }
    );
}

#[test]
fn daemon_config_update_merge_clears_stale_display_name_on_model_change() {
    let mut base = super::DaemonConfigUpdate {
        model: Some("primary".to_owned()),
        model_display_name: Some("Primary Pretty".to_owned()),
        context_window: Some(128_000),
        ..super::DaemonConfigUpdate::default()
    };

    base.merge(super::DaemonConfigUpdate {
        model: Some("uncataloged-model".to_owned()),
        model_display_name: None,
        context_window: None,
        ..super::DaemonConfigUpdate::default()
    });

    assert_eq!(base.model.as_deref(), Some("uncataloged-model"));
    assert_eq!(base.model_display_name, None);
    assert_eq!(base.context_window, None);

    base.merge(super::DaemonConfigUpdate {
        model: None,
        model_display_name: Some("Backfilled Name".to_owned()),
        context_window: Some(64_000),
        ..super::DaemonConfigUpdate::default()
    });

    assert_eq!(base.model.as_deref(), Some("uncataloged-model"));
    assert_eq!(base.model_display_name.as_deref(), Some("Backfilled Name"));
    assert_eq!(base.context_window, Some(64_000));
}

#[test]
fn parse_config_options_and_apply_event_handle_max_parallel_tool_calls() {
    let translated = translate_update(&json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [
            { "id": "max_parallel_tool_calls", "currentValue": "4" }
        ]
    }));
    assert_eq!(
        translated,
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                max_parallel_tool_calls: super::ConcurrencyUpdate::Limit(4),
                ..super::DaemonConfigUpdate::default()
            },
        }
    );

    let unlimited = translate_update(&json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [
            { "id": "max_parallel_tool_calls", "currentValue": "unlimited" }
        ]
    }));
    assert_eq!(
        unlimited,
        TranslatedSessionUpdate::ConfigOptionsUpdated {
            session_id: "s1".to_owned(),
            update: super::DaemonConfigUpdate {
                max_parallel_tool_calls: super::ConcurrencyUpdate::Unlimited,
                ..super::DaemonConfigUpdate::default()
            },
        }
    );

    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            max_parallel_tool_calls: super::ConcurrencyUpdate::Limit(8),
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.max_parallel_tool_calls(), Some(8));

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            max_parallel_tool_calls: super::ConcurrencyUpdate::Unlimited,
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.max_parallel_tool_calls(), None);
}

#[test]
fn translate_config_option_update_extracts_permission_classifier_from_mode_options() {
    let cases = [
        (
            "with_auto",
            "auto",
            json!([
                { "value": "manual", "name": "Manual" },
                { "value": "auto", "name": "Auto" }
            ]),
            SessionMode::Auto,
            Some(true),
        ),
        (
            "without_auto",
            "manual",
            json!([
                { "value": "manual", "name": "Manual" },
                { "value": "plan", "name": "Plan" }
            ]),
            SessionMode::Manual,
            Some(false),
        ),
    ];
    for (label, current, options, expected_mode, expected_classifier) in cases {
        assert_eq!(
            translate_update(&json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    { "id": "mode", "currentValue": current, "options": options }
                ]
            })),
            TranslatedSessionUpdate::ConfigOptionsUpdated {
                session_id: "s1".to_owned(),
                update: super::DaemonConfigUpdate {
                    model: None,
                    model_display_name: None,
                    context_window: None,
                    model_options: Vec::new(),
                    effort: super::EffortUpdate::Unchanged,
                    max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
                    mode: Some(expected_mode),
                    has_permission_classifier: expected_classifier,
                },
            },
            "case `{label}`"
        );
    }
}

#[test]
fn translate_session_update_handles_team_updates() {
    match translate_update(&json!({
        "sessionUpdate": "team_update",
        "event": "spawned",
        "name": "worker-1",
        "description": "scan repo",
        "model": "test-model",
        "lifecycle": "one_shot",
        "state": "running",
        "turns": 0
    })) {
        TranslatedSessionUpdate::Team(TeamEvent::Spawned(snap)) => {
            assert_eq!(snap.name, "worker-1");
            assert_eq!(snap.lifecycle, SpawnLifecycle::OneShot);
            assert_eq!(snap.state, TeammateState::Running);
            assert_eq!(snap.reasoning_effort, None);
            assert_eq!(snap.context_window, None);
        }
        other => panic!("expected TeamEvent::Spawned, got {other:?}"),
    }

    let team_with_options = translate_session_update(&json!({
        "sessionId": "root-1",
        "update": {
            "sessionUpdate": "team_update",
            "event": "spawned",
            "name": "worker-1",
            "description": "audit",
            "model": "test-model",
            "reasoningEffort": "high",
            "contextWindow": 200_000,
            "lifecycle": "persistent",
            "state": "running",
            "turns": 1,
            "sessionId": "child-1"
        }
    }));
    match team_with_options {
        TranslatedSessionUpdate::Team(TeamEvent::Spawned(snap)) => {
            assert_eq!(snap.name, "worker-1");
            assert_eq!(snap.reasoning_effort, Some(ReasoningEffort::High));
            assert_eq!(snap.context_window, Some(200_000));
            assert_eq!(snap.usage, ox_core::client::Usage::default());
        }
        other => panic!("expected Spawned team update, got {other:?}"),
    }

    let changed = translate_update(&json!({
        "sessionUpdate": "team_update",
        "event": "state_changed",
        "name": "w1",
        "model": "m",
        "state": "failed",
        "error": "boom",
        "turns": 3,
        "sessionId": "sub-1"
    }));
    assert!(matches!(
        changed,
        TranslatedSessionUpdate::Team(TeamEvent::StateChanged {
            state: TeammateState::Failed(ref err),
            turns: 3,
            ..
        }) if err == "boom"
    ));

    for (kind, extra) in [
        ("text_delta", json!({ "text": "hi" })),
        ("thinking_delta", json!({ "text": "hmm" })),
        (
            "tool_call_start",
            json!({ "toolCallId": "t1", "toolName": "read", "summary": "a.rs" }),
        ),
        (
            "tool_result",
            json!({ "toolCallId": "t1", "toolName": "read", "isError": true }),
        ),
        ("error", json!({ "message": "err" })),
        ("prompt_rejected", json!({ "reason": "hook" })),
    ] {
        let mut update = json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": "w1",
            "kind": kind
        });
        if let (Some(dst), Some(src)) = (update.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        assert!(
            matches!(
                translate_update(&update),
                TranslatedSessionUpdate::Team(TeamEvent::AgentEvent { .. })
            ),
            "expected TeamEvent::AgentEvent for {kind}"
        );
    }
}

#[test]
fn build_permission_request_tags_target_id_and_cacheability() {
    let req = RpcRequest::new(
        json!("ox-perm-42"),
        "session/request_permission",
        json!({
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "call-1",
                "title": "bash: cargo test",
                "rawInput": { "command": "cargo test" },
                "content": [{ "type": "content", "content": { "type": "text", "text": "Needs approval" } }]
            },
            "options": [
                { "optionId": "allow_once", "kind": "allow_once" },
                { "optionId": "reject_once", "kind": "reject_once" }
            ]
        }),
    );
    let (pending, allow_always, _rx, _scope_rx) =
        build_permission_request_from_rpc(&req, Some("s1")).expect("permission request");
    assert_eq!(pending.target, SessionTarget::Root);
    assert_eq!(pending.request_id.as_deref(), Some("ox-perm-42"));
    assert_eq!(pending.tool_name, "bash");
    assert_eq!(pending.reason.as_deref(), Some("Needs approval"));
    assert!(!allow_always);
    assert_eq!(pending.cache_target, PermissionCacheTarget::Uncacheable);

    let attached_req = RpcRequest::new(
        json!(99),
        "session/request_permission",
        json!({
            "sessionId": "sub-session",
            "toolCall": { "title": "bash", "rawInput": {} },
            "options": [{ "optionId": "allow_always" }]
        }),
    );
    let (attached, attached_allow_always, _, _) =
        build_permission_request_from_rpc(&attached_req, Some("primary"))
            .expect("permission request");
    assert_eq!(
        attached.target,
        SessionTarget::Attached("sub-session".to_owned())
    );
    assert_eq!(attached.request_id.as_deref(), Some("99"));
    assert!(attached_allow_always);
}

#[test]
fn cancel_request_dismisses_active_and_queued_permissions_without_sending_deny() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    let (tx1, mut rx1) = tokio::sync::oneshot::channel();
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    let req1 = PendingPermissionRequest::new("bash", json!({ "command": "ls" }), None, tx1)
        .with_request_id("ox-perm-1");
    let req2 = PendingPermissionRequest::new("bash", json!({ "command": "pwd" }), None, tx2)
        .with_request_id("ox-perm-2");

    _ = apply_daemon_host_event(DaemonHostEvent::PermissionRequest(req1), &mut app);
    _ = apply_daemon_host_event(DaemonHostEvent::PermissionRequest(req2), &mut app);
    assert!(app.active_permission_prompt().is_some());

    let control = apply_daemon_host_event(
        DaemonHostEvent::CancelPermissionRequest {
            request_id: "ox-perm-2".to_owned(),
        },
        &mut app,
    );
    assert!(matches!(control, LoopControl::Continue));
    assert!(app.active_permission_prompt().is_some());
    assert!(matches!(
        rx2.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));

    _ = apply_daemon_host_event(
        DaemonHostEvent::CancelPermissionRequest {
            request_id: "ox-perm-1".to_owned(),
        },
        &mut app,
    );
    assert!(app.active_permission_prompt().is_none());
    assert!(matches!(
        rx1.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
}

#[test]
fn replay_complete_clears_busy_status_for_idle_session_and_preserves_for_busy() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    _ = apply_daemon_host_event(
        DaemonHostEvent::OutOfBandAgentEvent {
            event: AgentEvent::TextDelta("replayed reply".to_owned()),
        },
        &mut app,
    );
    assert!(app.is_busy());

    _ = apply_daemon_host_event(DaemonHostEvent::ReplayComplete { is_busy: true }, &mut app);
    assert!(app.is_busy());

    _ = apply_daemon_host_event(DaemonHostEvent::ReplayComplete { is_busy: false }, &mut app);
    assert!(!app.is_busy());
}

#[test]
fn snapshot_reset_clears_transcript_before_replay_while_delta_preserves_existing() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    app.append_replayed_user_chunk(
        ContentBlock::Text {
            text: "first".to_owned(),
            citations: Vec::new(),
        },
        None,
        false,
    );
    assert_eq!(app.entries().len(), 1);

    _ = apply_daemon_host_event(
        DaemonHostEvent::OutOfBandAgentEvent {
            event: AgentEvent::TextDelta("reply".to_owned()),
        },
        &mut app,
    );
    assert_eq!(app.entries().len(), 2);

    _ = apply_daemon_host_event(DaemonHostEvent::SnapshotReset, &mut app);
    assert_eq!(app.entries(), []);
    _ = apply_daemon_host_event(
        DaemonHostEvent::UserMessageChunk {
            block: ContentBlock::Text {
                text: "first".to_owned(),
                citations: Vec::new(),
            },
            display: None,
            append: false,
        },
        &mut app,
    );
    assert_eq!(app.entries().len(), 1);
}

#[tokio::test]
async fn detach_in_standalone_mode_stays_in_tui_and_reports_hint() {
    let mut app = App::new("test-model");
    app.set_input("/detach".to_owned());
    let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(action, Some(AppAction::DetachSession));

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);
    let mut ctx = LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut host,
    };
    let control = handle_app_action(&mut ctx, AppAction::DetachSession)
        .await
        .expect("handle_app_action");
    assert!(matches!(control, LoopControl::Continue));
    assert!(app.entries().iter().any(|entry| {
        matches!(
            entry,
            TranscriptEntry::System(msg) if msg.contains("Cannot detach in standalone mode")
        )
    }));
}

#[test]
fn resume_merges_live_daemon_sessions_with_sqlite_and_ephemeral_badges() {
    let persisted = SessionSummary {
        id: "s-persisted".to_owned(),
        title: "Persisted".to_owned(),
        model: "test-model".to_owned(),
        working_dir: "/work".to_owned(),
        parent_session_id: None,
        created_at: 1000,
        updated_at: 2000,
        archived_at: None,
        message_count: 4,
        compaction_count: 0,
    };
    let mut state = ResumeState::new(vec![persisted], None);
    state.merge_live_sessions(vec![
        DaemonSessionInfo {
            session_id: "s-persisted".to_owned(),
            cwd: "/work".to_owned(),
            title: Some("Persisted".to_owned()),
            model: "test-model".to_owned(),
            mode: "manual".to_owned(),
            state: "running".to_owned(),
            attached_clients: 1,
            latest_seq: 5,
            created_at: None,
            updated_at: None,
        },
        DaemonSessionInfo {
            session_id: "s-ephemeral".to_owned(),
            cwd: "/work".to_owned(),
            title: None,
            model: "test-model".to_owned(),
            mode: "manual".to_owned(),
            state: "waiting_permission".to_owned(),
            attached_clients: 0,
            latest_seq: 2,
            created_at: None,
            updated_at: None,
        },
    ]);

    assert_eq!(state.sessions.len(), 2);
    assert_eq!(state.live_sessions["s-persisted"].label(false), "● running");
    assert_eq!(
        state.live_sessions["s-ephemeral"].label(false),
        "⏸ permission"
    );
    assert_eq!(state.live_sessions["s-persisted"].label(true), "* running");
    assert_eq!(
        state.live_sessions["s-ephemeral"].label(true),
        "|| permission"
    );
}

#[test]
fn observer_read_only_mode_blocks_mutations_rewind_and_mode_cycle_but_allows_detach() {
    let mut app = App::new("test-model")
        .with_daemon_mode(true)
        .with_read_only(true);
    app.append_replayed_user_chunk(
        ContentBlock::Text {
            text: "prior turn".to_owned(),
            citations: Vec::new(),
        },
        None,
        false,
    );
    assert!(app.active_session().is_read_only());

    app.set_input("hello world".to_owned());
    let submit = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(submit, None);

    app.set_input("/compact".to_owned());
    let compact = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(compact, None);

    let mode_cycle = app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(mode_cycle, None);
    assert_eq!(app.session_mode(), SessionMode::Manual);

    // Double Esc tries to open rewind picker, which must be blocked in read-only mode.
    app.set_input(String::new());
    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay().is_none());

    // `/mode`, `Alt+M`, and `Alt+T` are blocked in read-only observer mode.
    app.set_input("/mode".to_owned());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        None
    );
    assert!(app.overlay().is_none());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT)),
        None
    );
    assert!(app.overlay().is_none());
    assert!(
        app.notices()
            .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
            .is_none()
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT)),
        None
    );

    app.set_input("/detach".to_owned());
    let detach = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(detach, Some(AppAction::DetachSession));

    // Busy Ctrl+C must not interrupt or mutate transcript, and double Ctrl+C quits cleanly.
    app.apply_agent_event(AgentEvent::TextDelta("streaming".to_owned()));
    assert!(app.is_busy());
    let entries_before = app.entries().len();
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(app.entries().len(), entries_before);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(AppAction::Quit)
    );
}

#[test]
fn daemon_done_preserves_transcript_messages_for_rewind() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    _ = app.submit_user_blocks(vec![ox_core::message::ContentBlock::Text {
        text: "turn one".to_owned(),
        citations: Vec::new(),
    }]);
    assert_eq!(app.messages().len(), 1);
    app.apply_agent_event(AgentEvent::Done {
        reason: ox_core::agent::AgentStopReason::Completed(ox_core::client::StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    assert_eq!(app.messages().len(), 1);
}

#[test]
fn resume_overlay_renders_live_daemon_session_badges() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    app.set_input("/resume".to_owned());
    let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(action, None);
    assert_eq!(
        app.take_pending_action(),
        Some(AppAction::FetchDaemonSessions)
    );
    assert!(app.is_resume_picker_open());

    app.merge_daemon_sessions(vec![DaemonSessionInfo {
        session_id: "s-live-render".to_owned(),
        cwd: "/work".to_owned(),
        title: Some("Live Session".to_owned()),
        model: "test-model".to_owned(),
        mode: "manual".to_owned(),
        state: "running".to_owned(),
        attached_clients: 1,
        latest_seq: 3,
        created_at: None,
        updated_at: None,
    }]);

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("render");
    let buf = terminal.backend().buffer();
    let mut rendered = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(
        rendered.contains("Live Session"),
        "expected session title in rendered resume overlay:\n{rendered}"
    );
    assert!(
        rendered.contains("running"),
        "expected live running badge in rendered resume overlay:\n{rendered}"
    );
}

#[test]
fn apply_daemon_host_event_covers_all_variants() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    app.append_replayed_user_chunk(
        ContentBlock::Text {
            text: "first".to_owned(),
            citations: Vec::new(),
        },
        None,
        false,
    );

    _ = apply_daemon_host_event(
        DaemonHostEvent::UsageUpdate {
            used_tokens: 500,
            context_window: Some(100_000),
            cost_micros: Some(4200),
        },
        &mut app,
    );
    assert_eq!(app.context_window(), Some(100_000));
    assert_eq!(app.session_cost_micros(), Some(4200));

    _ = apply_daemon_host_event(
        DaemonHostEvent::ModeUpdated {
            mode: SessionMode::Auto,
        },
        &mut app,
    );
    assert_eq!(app.session_mode(), SessionMode::Auto);

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            model: Some("next-model".to_owned()),
            model_display_name: None,
            context_window: None,
            model_options: Vec::new(),
            effort: super::EffortUpdate::Set(ReasoningEffort::Medium),
            max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
            mode: Some(SessionMode::Yolo),
            has_permission_classifier: None,
        }),
        &mut app,
    );
    assert_eq!(app.model(), "next-model");
    assert_eq!(app.session_mode(), SessionMode::Yolo);

    _ = apply_daemon_host_event(
        DaemonHostEvent::TeamEvent(TeamEvent::Spawned(ox_core::subagent::TeammateSnapshot {
            name: "w1".to_owned(),
            description: "work".to_owned(),
            profile: None,
            model: "next-model".to_owned(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        })),
        &mut app,
    );
    assert_eq!(app.entries().len(), 1);
    _ = apply_daemon_host_event(
        DaemonHostEvent::SessionRewound {
            turn_index: 0,
            files_only: true,
        },
        &mut app,
    );
    assert_eq!(app.entries().len(), 1);
    _ = apply_daemon_host_event(
        DaemonHostEvent::SessionRewound {
            turn_index: 0,
            files_only: false,
        },
        &mut app,
    );
    assert_eq!(app.messages(), []);
    assert!(matches!(
        app.entries(),
        [TranscriptEntry::System(msg)] if msg.contains("rewound")
    ));
    _ = apply_daemon_host_event(
        DaemonHostEvent::ContextMetadata(ox_core::context::AgentContextMetadata::default()),
        &mut app,
    );
    _ = apply_daemon_host_event(
        DaemonHostEvent::SessionBound {
            session_id: "bound-1".to_owned(),
        },
        &mut app,
    );
    assert_eq!(app.session_id(), Some("bound-1"));

    let control =
        apply_daemon_host_event(DaemonHostEvent::Disconnected("eof".to_owned()), &mut app);
    assert!(matches!(control, LoopControl::Break));
}

#[test]
fn apply_daemon_host_event_updates_config_options_and_model_switch_result() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    let advertised = vec![crate::app::DaemonModelOption {
        value: "next-model".to_owned(),
        name: "next-model".to_owned(),
        description: Some("Next".to_owned()),
        display_name: Some("Next Pretty".to_owned()),
    }];

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            model: Some("next-model".to_owned()),
            model_display_name: None,
            context_window: Some(200_000),
            model_options: advertised.clone(),
            effort: super::EffortUpdate::Set(ReasoningEffort::Medium),
            max_parallel_tool_calls: super::ConcurrencyUpdate::Unchanged,
            mode: Some(SessionMode::Yolo),
            has_permission_classifier: None,
        }),
        &mut app,
    );
    assert_eq!(app.model(), "next-model");
    assert_eq!(app.model_display_name(), "Next Pretty");
    assert_eq!(app.context_window(), Some(200_000));
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Medium));
    assert_eq!(app.daemon_model_options(), advertised.as_slice());
    assert_eq!(app.session_mode(), SessionMode::Yolo);

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            model: Some("next-model".to_owned()),
            model_display_name: Some("Explicit Meta Name".to_owned()),
            context_window: Some(128_000),
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.model_display_name(), "Explicit Meta Name");
    assert_eq!(app.context_window(), Some(128_000));

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            mode: Some(SessionMode::Manual),
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Medium));
    assert_eq!(app.daemon_model_options(), advertised.as_slice());
    assert_eq!(app.session_mode(), SessionMode::Manual);

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            effort: super::EffortUpdate::Clear,
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.reasoning_effort(), None);
    assert_eq!(app.daemon_model_options(), advertised.as_slice());

    _ = apply_daemon_host_event(
        DaemonHostEvent::ModelSwitchResult(Ok("next-model".to_owned())),
        &mut app,
    );
    let ok_notice = app
        .notices()
        .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
        .expect("confirmed model switch notice");
    assert_eq!(ok_notice.severity, crate::notices::NoticeSeverity::Info);
    assert_eq!(ok_notice.message, "Model: Next Pretty");

    _ = apply_daemon_host_event(
        DaemonHostEvent::ConfigOptionsUpdated(super::DaemonConfigUpdate {
            model: Some("windowless-model".to_owned()),
            ..super::DaemonConfigUpdate::default()
        }),
        &mut app,
    );
    assert_eq!(app.model(), "windowless-model");
    assert_eq!(app.model_display_name(), "windowless-model");
    assert_eq!(app.context_window(), None);

    _ = apply_daemon_host_event(
        DaemonHostEvent::ModelSwitchResult(Err("unknown model".to_owned())),
        &mut app,
    );
    let err_notice = app
        .notices()
        .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
        .expect("rejected model switch notice");
    assert_eq!(err_notice.severity, crate::notices::NoticeSeverity::Error);
    assert_eq!(err_notice.message, "Failed to switch model: unknown model");
}

#[test]
fn apply_daemon_host_event_handles_notices_and_snapshot_reset() {
    let mut app = App::new("test-model").with_daemon_mode(true);

    for (level, expected_severity) in [
        ("error", crate::notices::NoticeSeverity::Error),
        ("warning", crate::notices::NoticeSeverity::Warn),
        ("accent", crate::notices::NoticeSeverity::Accent),
        ("info", crate::notices::NoticeSeverity::Info),
    ] {
        _ = apply_daemon_host_event(
            DaemonHostEvent::Notice {
                key: None,
                level: level.to_owned(),
                message: Some(format!("msg-{level}")),
                started_at_ms: None,
            },
            &mut app,
        );
        let current = app.notices().primary().expect("daemon notice");
        assert_eq!(current.severity, expected_severity);
        assert_eq!(current.message, format!("msg-{level}"));
    }

    let wall_now_ms = app.wall_clock_now_ms();
    _ = apply_daemon_host_event(
        DaemonHostEvent::Notice {
            key: Some("plugin.notice.goal.loop".to_owned()),
            level: "accent".to_owned(),
            message: Some("Goal loop active".to_owned()),
            started_at_ms: Some(wall_now_ms - 15_000),
        },
        &mut app,
    );
    let keyed = app
        .notices()
        .get("plugin.notice.goal.loop")
        .expect("keyed daemon notice");
    assert_eq!(keyed.severity, crate::notices::NoticeSeverity::Accent);
    assert_eq!(keyed.message, "Goal loop active");
    assert!(keyed.started_at.is_some());

    _ = apply_daemon_host_event(
        DaemonHostEvent::Notice {
            key: Some("plugin.notice.goal.loop".to_owned()),
            level: "accent".to_owned(),
            message: None,
            started_at_ms: None,
        },
        &mut app,
    );
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);

    // SnapshotReset clears persistent plugin notices when switching daemon sessions.
    _ = apply_daemon_host_event(
        DaemonHostEvent::Notice {
            key: Some("plugin.notice.goal.loop".to_owned()),
            level: "accent".to_owned(),
            message: Some("Session A loop".to_owned()),
            started_at_ms: None,
        },
        &mut app,
    );
    assert!(app.notices().get("plugin.notice.goal.loop").is_some());
    _ = apply_daemon_host_event(DaemonHostEvent::SnapshotReset, &mut app);
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);
}

#[test]
fn available_commands_update_registers_forwards_and_guards_read_only() {
    let submit_text = |text: &str| {
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
                citations: Vec::new(),
            }],
            context_tags: Vec::new(),
            display_content: None,
        })
    };
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    let translated = translate_session_update(&json!({
        "sessionId": "root-1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "schedule:schedule",
                    "description": "Manage scheduled jobs",
                    "input": { "hint": "list | add <spec>" },
                    "_meta": { "plugin": "schedule", "command": "schedule" }
                },
                { "name": "deploy", "description": "Run deploy skill" },
                { "name": "help", "description": "Daemon help should not clobber local /help" }
            ]
        }
    }));
    let TranslatedSessionUpdate::AvailableCommands {
        session_id,
        commands,
    } = translated
    else {
        panic!("expected AvailableCommands, got {translated:?}");
    };
    assert_eq!(session_id, "root-1");
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0].usage.as_deref(), Some("list | add <spec>"));

    let mut app = App::new("test-model").with_daemon_mode(true);
    _ = apply_daemon_host_event(
        DaemonHostEvent::AvailableCommands(commands.clone()),
        &mut app,
    );

    // Local /help stays local and is not clobbered by daemon advertisements.
    app.set_input("/help".to_owned());
    assert_eq!(app.handle_key(enter), None);
    assert!(app.overlay().is_some());
    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    let expected_schedule = Some(AppAction::InvokePluginCommand {
        plugin: "schedule".to_owned(),
        command: "schedule".to_owned(),
        args: "list".to_owned(),
    });

    // Daemon plugin commands resolve by unique suffix, while skills forward as prompts.
    app.set_input("/schedule list".to_owned());
    assert_eq!(app.handle_key(enter), expected_schedule);
    app.set_input("/deploy prod".to_owned());
    assert_eq!(app.handle_key(enter), submit_text("/deploy prod"));

    // Read-only observer mode allows daemon plugin commands (guarded client-side if they return
    // prompt mode) while blocking daemon skills with a notice and no unknown-command error.
    let mut ro_app = App::new("test-model")
        .with_daemon_mode(true)
        .with_read_only(true);
    _ = apply_daemon_host_event(DaemonHostEvent::AvailableCommands(commands), &mut ro_app);
    ro_app.set_input("/schedule list".to_owned());
    assert_eq!(ro_app.handle_key(enter), expected_schedule);
    ro_app.set_input("/deploy prod".to_owned());
    assert_eq!(ro_app.handle_key(enter), None);
    assert!(
        ro_app
            .notices()
            .get(crate::app::BUSY_COMMAND_NOTICE_KEY)
            .is_some_and(|n| n.message.contains("read-only"))
    );
    assert!(!ro_app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::System(msg) if msg.contains("unknown command")
    )));

    // A subsequent AvailableCommands update replaces stale daemon commands, keeping local ones.
    _ = apply_daemon_host_event(
        DaemonHostEvent::AvailableCommands(vec![DaemonCommandSpec {
            name: "audit".to_owned(),
            description: "Run audit".to_owned(),
            usage: None,
            requires_args: false,
            plugin_target: None,
            inline_trigger: None,
        }]),
        &mut app,
    );
    app.set_input("/audit".to_owned());
    assert_eq!(app.handle_key(enter), submit_text("/audit"));
    app.set_input("/deploy".to_owned());
    assert_eq!(app.handle_key(enter), None);
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::System(msg) if msg.contains("unknown command")
    )));

    // SnapshotReset clears previously advertised daemon commands.
    _ = apply_daemon_host_event(DaemonHostEvent::SnapshotReset, &mut app);
    app.set_input("/audit".to_owned());
    assert_eq!(app.handle_key(enter), None);
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::System(msg) if msg.contains("unknown command") && msg.contains("/audit")
    )));
}

#[test]
fn available_commands_update_preserves_requires_args_and_plugin_target() {
    let translated = translate_session_update(&json!({
        "sessionId": "root-1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "deploy:release",
                    "description": "Deploy target",
                    "input": { "hint": "[flag] <target>" },
                    "_meta": {
                        "plugin": "deploy",
                        "command": "release",
                        "requiresArgs": true
                    }
                },
                {
                    "name": "deploy:status",
                    "description": "Show deploy status",
                    "input": { "hint": "[flag]" },
                    "_meta": {
                        "plugin": "deploy",
                        "command": "status"
                    }
                },
                {
                    "name": "review",
                    "description": "Review target",
                    "input": { "hint": "<path>" },
                    "_meta": {
                        "requiresArgs": true
                    }
                }
            ]
        }
    }));

    assert_eq!(
        translated,
        TranslatedSessionUpdate::AvailableCommands {
            session_id: "root-1".to_owned(),
            commands: vec![
                DaemonCommandSpec {
                    name: "deploy:release".to_owned(),
                    description: "Deploy target".to_owned(),
                    usage: Some("[flag] <target>".to_owned()),
                    requires_args: true,
                    plugin_target: Some(PluginCommandTarget {
                        plugin: "deploy".to_owned(),
                        command: "release".to_owned(),
                    }),
                    inline_trigger: None,
                },
                DaemonCommandSpec {
                    name: "deploy:status".to_owned(),
                    description: "Show deploy status".to_owned(),
                    usage: Some("[flag]".to_owned()),
                    requires_args: false,
                    plugin_target: Some(PluginCommandTarget {
                        plugin: "deploy".to_owned(),
                        command: "status".to_owned(),
                    }),
                    inline_trigger: None,
                },
                DaemonCommandSpec {
                    name: "review".to_owned(),
                    description: "Review target".to_owned(),
                    usage: Some("<path>".to_owned()),
                    requires_args: true,
                    plugin_target: None,
                    inline_trigger: None,
                },
            ],
        }
    );
}

#[tokio::test]
async fn daemon_compact_outcome_does_not_duplicate_compaction_entry() {
    for (manual, trigger, expected_entry) in [
        (
            true,
            CompactionTrigger::Manual,
            "Compacted context (manual): 20 -> 4 messages (500 chars summary)",
        ),
        (
            false,
            CompactionTrigger::Auto,
            "Compacted context (auto): 20 -> 4 messages (500 chars summary)",
        ),
    ] {
        let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
        app.submit_user_message("hello".to_owned(), Vec::new());
        if manual {
            app.begin_manual_compaction();
        } else {
            app.apply_agent_event(AgentEvent::Done {
                messages: Vec::new(),
                reason: ox_core::agent::AgentStopReason::Completed(
                    ox_core::client::StopReason::EndTurn,
                ),
                turns: 1,
            });
        }
        _ = apply_daemon_host_event(
            DaemonHostEvent::OutOfBandAgentEvent {
                event: AgentEvent::Compacted {
                    before_messages: 20,
                    after_messages: 4,
                    summary_chars: 500,
                    trigger,
                    messages: Vec::new(),
                },
            },
            &mut app,
        );
        let mut host: TestHost<'_, TestBackend> = TestHost::default();
        let mut state = LoopState::new((80, 24), &mut app, &host);
        state.turn_persistence.reset(5);
        let entries_before = app.entries().len();
        let (generation, _cancel) = if manual {
            state.active_manual_compact.start()
        } else {
            state.active_idle_compact.start()
        };

        apply_compact_outcome(
            &mut app,
            CompactOutcome {
                generation,
                manual,
                result: Ok(CompactPrepared::Daemon),
            },
            &mut state,
            &mut host,
        )
        .await;

        assert!(!app.is_busy(), "manual={manual}");
        assert_eq!(app.entries().len(), entries_before, "manual={manual}");
        assert_eq!(
            state.turn_persistence.prefix_len(),
            app.root_messages().len(),
            "manual={manual}"
        );
        let compact_msgs: Vec<&str> = app
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::System(msg) if msg.contains("Compacted context") => {
                    Some(msg.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(compact_msgs, vec![expected_entry], "manual={manual}");
    }
}

fn agent_update(event: AgentEvent) -> TranslatedSessionUpdate {
    TranslatedSessionUpdate::Agent {
        session_id: "s1".to_owned(),
        event,
    }
}

fn translate_update(update: &serde_json::Value) -> TranslatedSessionUpdate {
    translate_session_update(&json!({ "sessionId": "s1", "update": update }))
}

fn notice_update(
    key: Option<&str>,
    level: &str,
    message: Option<&str>,
    started_at_ms: Option<i64>,
) -> TranslatedSessionUpdate {
    TranslatedSessionUpdate::Notice {
        session_id: "s1".to_owned(),
        key: key.map(str::to_owned),
        level: level.to_owned(),
        message: message.map(str::to_owned),
        started_at_ms,
    }
}

#[test]
fn translate_steering_injected_preserves_background_notification_and_attachment_order() {
    let notification = ox_core::message::BackgroundNotification::Subagent(
        ox_core::message::SubagentNotification {
            agent_name: "worker-1".to_owned(),
            description: "run checks".to_owned(),
            status: ox_core::message::SubagentNotificationStatus::Completed,
            summary: "all green".to_owned(),
            detail: "full log".to_owned(),
        },
    );
    let display_json =
        serde_json::to_value(ox_core::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![notification.clone()],
        })
        .expect("serialize display");

    let peer_translated = translate_update(&json!({
        "sessionUpdate": "steering_injected",
        "mode": "queue",
        "origin": "peer_mail",
        "content": [{ "type": "text", "text": "raw peer text" }],
        "display": display_json,
    }));
    let TranslatedSessionUpdate::Agent {
        event: peer_event, ..
    } = peer_translated
    else {
        panic!("expected Agent event for peer_mail steering_injected");
    };
    assert!(matches!(
        &peer_event,
        AgentEvent::SteeringInjected {
            origin: SteeringOrigin::PeerMail,
            mode: SteeringMode::Queue,
            ..
        }
    ));

    let mut app = App::new("test-model").with_daemon_mode(true);
    app.apply_agent_event(peer_event);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::BackgroundNotification {
            notifications: vec![notification],
        }]
    );

    let user_translated = translate_update(&json!({
        "sessionUpdate": "steering_injected",
        "mode": "interrupt",
        "origin": "user",
        "content": [
            { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
            { "type": "text", "text": "look at this" },
        ],
    }));
    let TranslatedSessionUpdate::Agent {
        event: user_event, ..
    } = user_translated
    else {
        panic!("expected Agent event for user steering_injected");
    };
    let AgentEvent::SteeringInjected {
        ref message,
        mode,
        origin,
    } = user_event
    else {
        panic!("expected SteeringInjected");
    };
    assert_eq!(mode, SteeringMode::Interrupt);
    assert_eq!(origin, SteeringOrigin::User);
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: None,
                source: ox_core::message::AttachmentSource::Base64 {
                    data: "aGVsbG8=".to_owned(),
                },
            },
            ContentBlock::Text {
                text: "look at this".to_owned(),
                citations: Vec::new(),
            },
        ]
    );
}

#[test]
fn replayed_user_chunks_coalesce_attachments_and_background_notifications() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    let apply_update = |app: &mut App, update: serde_json::Value| {
        let translated = translate_session_update(&json!({ "sessionId": "s1", "update": update }));
        let TranslatedSessionUpdate::UserMessageChunk {
            block,
            display,
            append,
            ..
        } = translated
        else {
            panic!("expected UserMessageChunk");
        };
        _ = apply_daemon_host_event(
            DaemonHostEvent::UserMessageChunk {
                block,
                display,
                append,
            },
            app,
        );
    };

    apply_update(
        &mut app,
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }
        }),
    );
    apply_update(
        &mut app,
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "caption" },
            "append": true
        }),
    );

    assert_eq!(app.entries().len(), 1);
    let TranscriptEntry::User(ref user_msg) = app.entries()[0] else {
        panic!("expected coalesced User entry");
    };
    assert_eq!(
        user_msg.parts(),
        &[
            crate::app::UserMessagePart::Attachment {
                index: 1,
                media_type: "image/png".to_owned(),
                filename: None,
            },
            crate::app::UserMessagePart::Text(" caption".to_owned()),
        ]
    );

    let notification = ox_core::message::BackgroundNotification::Subagent(
        ox_core::message::SubagentNotification {
            agent_name: "scout".to_owned(),
            description: "audit".to_owned(),
            status: ox_core::message::SubagentNotificationStatus::Completed,
            summary: "ok".to_owned(),
            detail: "details".to_owned(),
        },
    );
    apply_update(
        &mut app,
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "raw body" },
            "display": ox_core::message::MessageDisplay::BackgroundNotifications {
                notifications: vec![notification.clone()],
            }
        }),
    );
    assert_eq!(app.entries().len(), 2);
    assert_eq!(
        app.entries()[1],
        TranscriptEntry::BackgroundNotification {
            notifications: vec![notification],
        }
    );

    // A continuation chunk arriving after a non-user entry must not mutate the prior user message.
    app.apply_agent_event(AgentEvent::TextDelta("assistant reply".to_owned()));
    let messages_before = app.root_messages().len();
    app.append_replayed_user_chunk(
        ContentBlock::Text {
            text: "detached chunk".to_owned(),
            citations: Vec::new(),
        },
        None,
        true,
    );
    assert_eq!(app.root_messages().len(), messages_before + 1);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::User(crate::app::UserMessage::from(
            "detached chunk"
        )))
    );
}

#[test]
fn daemon_pending_steering_strip_recall_promote_restore_and_clear() {
    let mut app = App::new("test-model").with_daemon_mode(true);
    _ = app.submit_user_message("hello".to_owned(), Vec::new());
    assert!(app.is_busy());

    let translated = translate_update(&json!({
        "sessionUpdate": "steering_queue_update",
        "pending": [
            { "mode": "queue", "content": [{ "type": "text", "text": "follow up" }] }
        ]
    }));
    let TranslatedSessionUpdate::SteeringQueueUpdated { pending, .. } = translated else {
        panic!("expected SteeringQueueUpdated");
    };
    _ = apply_daemon_host_event(DaemonHostEvent::SteeringQueueUpdated { pending }, &mut app);
    assert_eq!(app.pending_steering().len(), 1);

    // Up with empty composer requests daemon recall, and SteeringRecalled prepends blocks without
    // clobbering concurrent typing, preserving attachments.
    let recall_action = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(recall_action, Some(AppAction::RecallPendingSteering));
    app.set_input("draft".to_owned());
    _ = apply_daemon_host_event(
        DaemonHostEvent::SteeringRecalled {
            message: SteeringMessage::blocks(vec![
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    source: ox_core::message::AttachmentSource::Base64 {
                        data: "aGVsbG8=".to_owned(),
                    },
                },
                ContentBlock::Text {
                    text: "follow up".to_owned(),
                    citations: Vec::new(),
                },
            ]),
        },
        &mut app,
    );
    assert!(app.input().contains("follow up"));
    assert!(app.input().contains("draft"));
    let resubmitted = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Some(AppAction::Steer { message, .. }) = resubmitted else {
        panic!("expected resubmitted Steer action, got {resubmitted:?}");
    };
    assert!(
        message.content().iter().any(|block| matches!(
            block,
            ContentBlock::Attachment { media_type, .. } if media_type == "image/png"
        )),
        "recalled image attachment must survive prepend_blocks and resubmit"
    );
    assert_eq!(app.input(), "");

    // Empty Esc, Ctrl+Enter, and Alt+Enter promote queued daemon steering, unlike empty Enter.
    let esc_promote_action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(esc_promote_action, Some(AppAction::PromotePendingSteering));
    assert!(!app.has_pending_chord());
    let promote_action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert_eq!(promote_action, Some(AppAction::PromotePendingSteering));
    let alt_promote_action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(alt_promote_action, Some(AppAction::PromotePendingSteering));
    let empty_enter_action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(empty_enter_action, None);

    // Non-empty Esc does not promote queued daemon steering or submit the draft.
    app.set_input("draft".to_owned());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert_eq!(app.input(), "draft");
    app.set_input(String::new());

    // Read-write turn Done restores unconsumed daemon pending steering into composer and clears it.
    app.apply_agent_event(AgentEvent::Done {
        reason: ox_core::agent::AgentStopReason::Completed(ox_core::client::StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    assert_eq!(app.pending_steering(), Vec::new());
    assert_eq!(app.input(), "follow up");
}

#[test]
fn daemon_pending_steering_observer_and_reset_paths() {
    let mut observer = App::new("test-model")
        .with_daemon_mode(true)
        .with_read_only(true);
    observer.apply_agent_event(AgentEvent::TextDelta("working".to_owned()));
    assert!(observer.is_busy());
    _ = apply_daemon_host_event(
        DaemonHostEvent::SteeringQueueUpdated {
            pending: vec![SteeringMessage::text("peer queued")],
        },
        &mut observer,
    );
    assert_eq!(observer.pending_steering().len(), 1);
    assert_eq!(
        observer.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        None
    );
    assert_eq!(
        observer.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert_eq!(
        observer.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        observer.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        None
    );
    let mut observer_terminal = Terminal::new(TestBackend::new(80, 14)).expect("terminal");
    observer_terminal
        .draw(|frame| crate::render::ui::render(&observer, frame))
        .expect("render observer");
    let observer_screen = crate::test_support::buffer_text(observer_terminal.backend().buffer());
    assert!(
        !observer_screen.contains("send now"),
        "read-only observer must hide send-now hint:\n{observer_screen}"
    );
    _ = apply_daemon_host_event(
        DaemonHostEvent::SteeringRecalled {
            message: SteeringMessage::text("should not load"),
        },
        &mut observer,
    );
    assert_eq!(observer.input(), "");
    observer.apply_agent_event(AgentEvent::Done {
        reason: ox_core::agent::AgentStopReason::Completed(ox_core::client::StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    assert_eq!(observer.pending_steering(), Vec::new());
    assert_eq!(observer.input(), "");

    let mut app = App::new("test-model").with_daemon_mode(true);
    for clear_event in [
        DaemonHostEvent::SteeringQueueUpdated {
            pending: Vec::new(),
        },
        DaemonHostEvent::SnapshotReset,
        DaemonHostEvent::ReplayComplete { is_busy: false },
    ] {
        _ = apply_daemon_host_event(
            DaemonHostEvent::SteeringQueueUpdated {
                pending: vec![SteeringMessage::text("queued")],
            },
            &mut app,
        );
        assert_eq!(app.pending_steering().len(), 1);
        _ = apply_daemon_host_event(clear_event, &mut app);
        assert_eq!(app.pending_steering(), Vec::new());
    }
}

#[test]
fn turn_complete_clears_busy_status_and_finalizes_running_tools_after_out_of_band_turn() {
    assert_eq!(
        translate_update(&json!({ "sessionUpdate": "turn_complete" })),
        TranslatedSessionUpdate::TurnComplete {
            session_id: "s1".to_owned(),
        }
    );

    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    _ = apply_daemon_host_event(
        DaemonHostEvent::OutOfBandAgentEvent {
            event: AgentEvent::ToolCallStart {
                id: "call-oob-1".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({ "command": "sleep 60" }),
                summary: Some("sleep 60".to_owned()),
            },
        },
        &mut app,
    );
    assert!(app.is_busy());
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(_),
            ..
        } if id == "call-oob-1"
    )));

    _ = apply_daemon_host_event(DaemonHostEvent::TurnComplete, &mut app);
    assert!(!app.is_busy());
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Error(_),
            ..
        } if id == "call-oob-1"
    )));
}

#[tokio::test]
async fn handle_daemon_select_ignores_turn_complete_during_active_turn_or_manual_compact() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();

    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    app.apply_agent_event(AgentEvent::Compacting {
        attempt: 1,
        max_attempts: 1,
    });
    assert!(app.is_busy());
    let mut state = LoopState::new((80, 24), &mut app, &host);
    let (_gen, _cancel) = state.active_manual_compact.start();
    let timer = tokio::time::sleep(std::time::Duration::from_secs(60));
    tokio::pin!(timer);

    let ctrl = handle_daemon_select(
        Some(DaemonHostEvent::TurnComplete),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
        timer.as_mut(),
    )
    .await
    .expect("handle_daemon_select during compact");
    assert!(matches!(ctrl, LoopControl::Continue));
    assert!(
        app.is_busy(),
        "TurnComplete must not clear busy status during active manual compaction"
    );

    let mut app2 = App::new(TEST_MODEL).with_daemon_mode(true);
    app2.apply_agent_event(AgentEvent::TextDelta("streaming".to_owned()));
    assert!(app2.is_busy());
    let mut state2 = LoopState::new((80, 24), &mut app2, &host);
    state2.active_turn.stream = Some(Box::pin(futures_util::stream::pending()));

    let ctrl2 = handle_daemon_select(
        Some(DaemonHostEvent::TurnComplete),
        &mut terminal,
        &mut app2,
        &mut state2,
        &mut host,
        timer.as_mut(),
    )
    .await
    .expect("handle_daemon_select during foreground turn");
    assert!(matches!(ctrl2, LoopControl::Continue));
    assert!(
        app2.is_busy(),
        "TurnComplete must not clear busy status during an active foreground turn"
    );
}

#[tokio::test]
async fn handle_daemon_select_drains_ready_stream_events_before_steering_queue_update() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    _ = app.submit_user_message("initial".to_owned(), Vec::new());
    app.set_daemon_pending_steering(vec![SteeringMessage::text("redirect")]);
    assert_eq!(app.pending_steering().len(), 1);

    let mut state = LoopState::new((80, 24), &mut app, &host);
    let ready = futures_util::stream::iter(vec![
        AgentEvent::TextDelta("before-steer".to_owned()),
        AgentEvent::SteeringInjected {
            message: Message::user("redirect"),
            mode: SteeringMode::Interrupt,
            origin: SteeringOrigin::User,
        },
    ]);
    state.active_turn.stream = Some(Box::pin(ready.chain(futures_util::stream::pending())));

    let timer = tokio::time::sleep(std::time::Duration::from_secs(60));
    tokio::pin!(timer);

    let ctrl = handle_daemon_select(
        Some(DaemonHostEvent::SteeringQueueUpdated {
            pending: Vec::new(),
        }),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
        timer.as_mut(),
    )
    .await
    .expect("handle_daemon_select for SteeringQueueUpdated");
    assert!(matches!(ctrl, LoopControl::Continue));

    let entries = app.entries();
    let assistant_pos = entries
        .iter()
        .position(|e| matches!(e, TranscriptEntry::Assistant(text) if text == "before-steer"))
        .expect("ready TextDelta must be drained before SteeringQueueUpdated");
    let steer_pos = entries
        .iter()
        .position(|e| *e == TranscriptEntry::User("redirect".into()))
        .expect("ready SteeringInjected must be drained before SteeringQueueUpdated");
    assert!(
        assistant_pos < steer_pos,
        "ready stream events must preserve order: {entries:?}"
    );
    assert!(
        app.pending_steering().is_empty(),
        "SteeringQueueUpdated must clear pending steering after draining ready stream events"
    );
    assert!(
        state.active_turn.stream.is_some(),
        "pending tail of active turn stream must remain attached"
    );
}
