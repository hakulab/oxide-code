use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use ox_jsonrpc::INVALID_PARAMS;
use serde_json::{Value, json};

use super::{
    ContextUsageDelta, DEFAULT_PLUGIN_TIMEOUT_MS, EnqueueDelivery, FileChangeSnapshot,
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
    HOST_METHOD_NOTICE, HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE, HookEvent, HookInput,
    HostAskPermissionParams, HostCapabilities, HostCompleteParams, HostCompleteResult,
    HostEmitHintResult, HostEnqueuePromptParams, HostEnqueuePromptResult, HostInvokeToolParams,
    HostListPeersParams, HostLogLevel, HostLogParams, HostNoticeParams, HostRequest,
    HostSendMessageParams, HostStandingStateParams, InitializeParams, METHOD_STATS_SUMMARY,
    PROTOCOL_VERSION, PluginCapabilities, PluginConfig, PluginHint, PluginNoticeSeverity,
    PluginServiceState, ReasoningEffort, ReconciledSessionContext, SessionContextSnapshot,
    SessionMode, StatsSummaryParams, StatsSummaryResult, StatsWindow, TaskCancelParams,
    TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream, ToolCallParams,
    ToolCallResult, WireAttachmentSource, WireContentBlock, WireMessage, WireRole,
};

#[test]
fn host_request_parse_handles_mailbox_methods_and_invalid_params() {
    let send_parsed = HostRequest::parse(
        HOST_METHOD_SEND_MESSAGE,
        json!({ "to": "reviewer", "body": "ready", "from": "worker" }),
    )
    .expect("parse host/send_message");
    assert_eq!(
        send_parsed,
        Some(HostRequest::SendMessage(HostSendMessageParams {
            to: "reviewer".into(),
            body: "ready".into(),
            from: Some("worker".into()),
            session_id: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(HOST_METHOD_LIST_PEERS, json!({})).expect("parse empty object"),
        Some(HostRequest::ListPeers(HostListPeersParams::default()))
    );
    assert_eq!(
        HostRequest::parse(HOST_METHOD_LIST_PEERS, Value::Null).expect("parse null"),
        Some(HostRequest::ListPeers(HostListPeersParams::default()))
    );

    let send_err = HostRequest::parse(HOST_METHOD_SEND_MESSAGE, json!({})).unwrap_err();
    assert_eq!(send_err.code, INVALID_PARAMS);
    assert!(send_err.message.contains(HOST_METHOD_SEND_MESSAGE));

    let list_err = HostRequest::parse(HOST_METHOD_LIST_PEERS, json!("bad")).unwrap_err();
    assert_eq!(list_err.code, INVALID_PARAMS);
    assert!(list_err.message.contains(HOST_METHOD_LIST_PEERS));
}

#[test]
fn host_request_parse_handles_remaining_variants_and_unknown_methods() {
    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_LOG,
            json!({ "level": "warn", "message": "heads up" }),
        )
        .expect("parse host/log"),
        Some(HostRequest::Log(HostLogParams {
            level: HostLogLevel::Warn,
            message: "heads up".into(),
            target: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_ASK_PERMISSION,
            json!({ "tool_name": "bash", "arguments": { "cmd": "ls" }, "reason": "inspect" }),
        )
        .expect("parse host/ask_permission"),
        Some(HostRequest::AskPermission(HostAskPermissionParams {
            tool_name: "bash".into(),
            arguments: json!({ "cmd": "ls" }),
            reason: Some("inspect".into()),
            session_id: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "read", "arguments": { "path": "a.rs" } }),
        )
        .expect("parse host/invoke_tool"),
        Some(HostRequest::InvokeTool(HostInvokeToolParams {
            name: "read".into(),
            arguments: json!({ "path": "a.rs" }),
            session_id: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "summarize", "max_tokens": 64 }),
        )
        .expect("parse host/complete"),
        Some(HostRequest::Complete(HostCompleteParams {
            prompt: "summarize".into(),
            system: None,
            model: None,
            profile: None,
            reasoning_effort: None,
            max_tokens: Some(64),
            session_id: None,
            timeout_ms: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(HOST_METHOD_EMIT_HINT, json!({ "id": "h1", "text": "tip" }))
            .expect("parse host/emit_hint"),
        Some(HostRequest::EmitHint(PluginHint {
            id: "h1".into(),
            text: "tip".into(),
            priority: 0,
        }))
    );

    assert_eq!(
        HostRequest::parse("custom/unknown", json!({})).expect("unknown method"),
        None
    );
}

#[test]
fn host_complete_result_round_trips_optional_stop_reason_and_legacy_json() {
    let without_reason = HostCompleteResult {
        content: "done".into(),
        stop_reason: None,
    };
    let encoded_without =
        serde_json::to_value(&without_reason).expect("serialize HostCompleteResult without reason");
    assert_eq!(encoded_without, json!({ "content": "done" }));
    assert!(encoded_without.get("stop_reason").is_none());
    let decoded_without: HostCompleteResult =
        serde_json::from_value(encoded_without).expect("deserialize legacy HostCompleteResult");
    assert_eq!(decoded_without, without_reason);

    let with_reason = HostCompleteResult {
        content: "truncated".into(),
        stop_reason: Some("max_tokens".into()),
    };
    let encoded_with =
        serde_json::to_value(&with_reason).expect("serialize HostCompleteResult with reason");
    assert_eq!(
        encoded_with,
        json!({ "content": "truncated", "stop_reason": "max_tokens" })
    );
    let decoded_with: HostCompleteResult =
        serde_json::from_value(encoded_with).expect("deserialize HostCompleteResult with reason");
    assert_eq!(decoded_with, with_reason);
}

#[test]
fn host_emit_hint_result_round_trips_and_omits_unset_reason() {
    let accepted = HostEmitHintResult {
        accepted: true,
        reason: None,
    };
    let encoded_accepted = serde_json::to_value(&accepted).expect("serialize accepted hint result");
    assert_eq!(encoded_accepted, json!({ "accepted": true }));
    assert_eq!(
        serde_json::from_value::<HostEmitHintResult>(encoded_accepted)
            .expect("deserialize accepted hint result"),
        accepted
    );

    let rejected = HostEmitHintResult {
        accepted: false,
        reason: Some("invalid hint".into()),
    };
    let encoded_rejected = serde_json::to_value(&rejected).expect("serialize rejected hint result");
    assert_eq!(
        encoded_rejected,
        json!({ "accepted": false, "reason": "invalid hint" })
    );
    assert_eq!(
        serde_json::from_value::<HostEmitHintResult>(encoded_rejected)
            .expect("deserialize rejected hint result"),
        rejected
    );
}

#[test]
fn initialize_params_deserializes_typed_config_and_defaults_when_omitted() {
    #[derive(Debug, Default, PartialEq, Eq, serde::Deserialize)]
    struct CustomConfig {
        #[serde(default)]
        retries: u32,
    }

    let present: InitializeParams<CustomConfig> =
        serde_json::from_value(json!({ "config": { "retries": 3 } }))
            .expect("deserialize present typed config");
    assert_eq!(present.protocol_version, PROTOCOL_VERSION);
    assert_eq!(present.config, CustomConfig { retries: 3 });

    let omitted: InitializeParams<CustomConfig> =
        serde_json::from_value(json!({})).expect("deserialize omitted typed config");
    assert_eq!(omitted.protocol_version, PROTOCOL_VERSION);
    assert_eq!(omitted.config, CustomConfig::default());
}

#[test]
fn plugin_capabilities_is_empty_tracks_every_flag() {
    let empty = PluginCapabilities::default();
    assert!(empty.is_empty());

    for caps in [
        PluginCapabilities {
            cancellation: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            dynamic_commands: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            dynamic_prompt_sections: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            background_tasks: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            task_detach: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            service_restart: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            permission_classifier: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            stats_summary: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            standing_hooks: true,
            ..PluginCapabilities::default()
        },
    ] {
        assert!(!caps.is_empty(), "{caps:?} should not be empty");
    }
}

#[test]
fn plugin_service_state_deserializes_unrecognized_variants_as_unknown() {
    let parsed: PluginServiceState =
        serde_json::from_value(json!("warming_up")).expect("deserialize unknown state");
    assert_eq!(parsed, PluginServiceState::Unknown);
}

#[test]
fn reasoning_effort_display_and_from_str_round_trip() {
    for &effort in ReasoningEffort::ALL {
        let label = effort.to_string();
        assert_eq!(
            ReasoningEffort::from_str(&label).expect("parse effort"),
            effort
        );
        assert_eq!(
            ReasoningEffort::from_str(&format!("  {}  ", label.to_ascii_uppercase()))
                .expect("parse padded uppercase effort"),
            effort
        );
    }

    let err = ReasoningEffort::from_str("turbo").expect_err("unknown effort must fail");
    assert!(err.contains("invalid reasoning effort `turbo`"));
}

#[test]
fn session_mode_defaults_cycling_and_from_str() {
    assert_eq!(SessionMode::default_for_classifier(true), SessionMode::Auto);
    assert_eq!(
        SessionMode::default_for_classifier(false),
        SessionMode::Manual
    );

    assert_eq!(SessionMode::available(true), SessionMode::ALL);
    assert_eq!(
        SessionMode::available(false),
        SessionMode::WITHOUT_CLASSIFIER
    );

    assert_eq!(SessionMode::Auto.next(), SessionMode::Plan);
    assert_eq!(SessionMode::Plan.next(), SessionMode::Manual);
    assert_eq!(SessionMode::Manual.next(), SessionMode::Yolo);
    assert_eq!(SessionMode::Yolo.next(), SessionMode::Auto);

    assert_eq!(
        SessionMode::Auto.next_for_classifier(true),
        SessionMode::Plan
    );
    assert_eq!(
        SessionMode::Manual.next_for_classifier(false),
        SessionMode::Plan
    );
    assert_eq!(
        SessionMode::Plan.next_for_classifier(false),
        SessionMode::Yolo
    );
    assert_eq!(
        SessionMode::Yolo.next_for_classifier(false),
        SessionMode::Manual
    );
    assert_eq!(
        SessionMode::Auto.next_for_classifier(false),
        SessionMode::Manual
    );

    for &mode in SessionMode::ALL {
        let label = mode.to_string();
        assert_eq!(SessionMode::from_str(&label).expect("parse mode"), mode);
        assert_eq!(
            SessionMode::from_str(&format!("  {}  ", label.to_ascii_uppercase()))
                .expect("parse padded uppercase mode"),
            mode
        );
    }

    let err = SessionMode::from_str("turbo").expect_err("unknown mode must fail");
    assert!(err.contains("unknown session mode `turbo`"));
}

#[test]
fn plugin_config_enabled_and_timeout_defaults_and_overrides() {
    let base = PluginConfig {
        name: "demo".into(),
        command: Vec::new(),
        enabled: None,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert!(base.is_enabled());
    assert_eq!(
        base.timeout(),
        Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS))
    );

    let disabled_unbounded = PluginConfig {
        enabled: Some(false),
        timeout_ms: Some(0),
        ..base.clone()
    };
    assert!(!disabled_unbounded.is_enabled());
    assert_eq!(disabled_unbounded.timeout(), None);

    let custom = PluginConfig {
        enabled: Some(true),
        timeout_ms: Some(2_500),
        ..base
    };
    assert!(custom.is_enabled());
    assert_eq!(custom.timeout(), Some(Duration::from_millis(2_500)));
}

#[test]
fn plugin_config_startup_timeout_resolution() {
    let base = PluginConfig {
        name: "demo".into(),
        command: Vec::new(),
        enabled: None,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    let cases = [
        (
            "both unset defaults to DEFAULT_PLUGIN_TIMEOUT_MS",
            None,
            None,
            Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)),
        ),
        (
            "unbounded rpc timeout falls back to DEFAULT_PLUGIN_TIMEOUT_MS",
            Some(0),
            None,
            Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)),
        ),
        (
            "positive rpc timeout inherited when startup_timeout_ms unset",
            Some(45_000),
            None,
            Some(Duration::from_secs(45)),
        ),
        (
            "startup_timeout_ms=0 disables host startup timeout",
            Some(0),
            Some(0),
            None,
        ),
        (
            "explicit startup_timeout_ms overrides default",
            None,
            Some(60_000),
            Some(Duration::from_secs(60)),
        ),
        (
            "explicit startup_timeout_ms overrides rpc timeout_ms",
            Some(10_000),
            Some(60_000),
            Some(Duration::from_secs(60)),
        ),
    ];

    for (label, timeout_ms, startup_timeout_ms, expected) in cases {
        let cfg = PluginConfig {
            timeout_ms,
            startup_timeout_ms,
            ..base.clone()
        };
        assert_eq!(cfg.startup_timeout(), expected, "{label}");
    }
}

#[test]
fn tool_call_params_defaults_missing_arguments_to_empty_object() {
    let name_only: ToolCallParams =
        serde_json::from_str(r#"{"name": "echo"}"#).expect("parse params without arguments");
    assert_eq!(name_only.arguments, json!({}));
}

#[test]
fn tool_call_result_and_file_change_snapshot_round_trip_and_omit_defaults() {
    let empty_result = ToolCallResult {
        content: "ok".into(),
        is_error: false,
        display: None,
        file_changes: Vec::new(),
    };
    let empty_json = serde_json::to_value(&empty_result).expect("serialize empty result");
    assert_eq!(empty_json, json!({ "content": "ok" }));

    let snapshot = FileChangeSnapshot {
        path: PathBuf::from("/tmp/example.rs"),
        existed: true,
        staged_pre_path: Some(PathBuf::from("/tmp/ox-snap-123")),
        pre_size_bytes: Some(42),
        pre_mode: Some(0o644),
        oversized: false,
        post_sha256: "deadbeef".into(),
    };
    let snap_json = serde_json::to_value(&snapshot).expect("serialize snapshot");
    assert!(
        snap_json.get("oversized").is_none(),
        "false oversized flag must be omitted"
    );
    let parsed_snap: FileChangeSnapshot =
        serde_json::from_value(snap_json).expect("deserialize snapshot");
    assert_eq!(parsed_snap, snapshot);

    let full_result = ToolCallResult {
        content: "edited".into(),
        is_error: false,
        display: None,
        file_changes: vec![snapshot],
    };
    let encoded = serde_json::to_string(&full_result).expect("serialize full result");
    let decoded: ToolCallResult = serde_json::from_str(&encoded).expect("deserialize full result");
    assert_eq!(decoded, full_result);
}

#[test]
fn context_usage_delta_computes_sign_and_magnitude() {
    let positive = ContextUsageDelta::between(40_000, 28_000).expect("positive delta");
    let negative = ContextUsageDelta::between(30_000, 40_000).expect("negative delta");
    let exact = ContextUsageDelta::between(25_000, 25_000);

    assert_eq!(positive, ContextUsageDelta::Positive(12_000));
    assert_eq!(positive.sign(), '+');
    assert_eq!(positive.magnitude(), 12_000);

    assert_eq!(negative, ContextUsageDelta::Negative(10_000));
    assert_eq!(negative.sign(), '-');
    assert_eq!(negative.magnitude(), 10_000);

    assert_eq!(exact, None);
}

#[test]
fn session_context_reconcile_handles_deltas_and_exact_match() {
    let base = SessionContextSnapshot {
        context_window: Some(100_000),
        ..SessionContextSnapshot::default()
    };
    let cases = [
        (
            "positive delta with attachments",
            SessionContextSnapshot {
                latest_context_tokens: 40_000,
                instructions_tokens: 4_000,
                skills_tokens: 1_000,
                tool_schema_tokens: 5_000,
                user_tokens: 6_000,
                assistant_tokens: 9_000,
                attachment_tokens: 3_000,
                ..base.clone()
            },
            ReconciledSessionContext {
                instructions_tokens: 4_000,
                system_tokens: 5_000,
                estimated_used: 28_000,
                used: 40_000,
                is_provider_reported: true,
                provider_delta: Some(ContextUsageDelta::Positive(12_000)),
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(60_000),
                window_overage: 0,
            },
        ),
        (
            "negative delta",
            SessionContextSnapshot {
                latest_context_tokens: 30_000,
                instructions_tokens: 5_000,
                tool_schema_tokens: 10_000,
                user_tokens: 12_000,
                assistant_tokens: 13_000,
                ..base.clone()
            },
            ReconciledSessionContext {
                instructions_tokens: 5_000,
                system_tokens: 5_000,
                estimated_used: 40_000,
                used: 30_000,
                is_provider_reported: true,
                provider_delta: Some(ContextUsageDelta::Negative(10_000)),
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(70_000),
                window_overage: 0,
            },
        ),
        (
            "exact provider match",
            SessionContextSnapshot {
                latest_context_tokens: 25_000,
                instructions_tokens: 5_000,
                tool_schema_tokens: 5_000,
                user_tokens: 6_000,
                assistant_tokens: 9_000,
                ..base
            },
            ReconciledSessionContext {
                instructions_tokens: 5_000,
                system_tokens: 5_000,
                estimated_used: 25_000,
                used: 25_000,
                is_provider_reported: true,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(75_000),
                window_overage: 0,
            },
        ),
    ];

    for (label, snapshot, expected) in cases {
        assert_eq!(snapshot.reconcile(), expected, "case `{label}`");
    }
}

#[test]
fn session_context_reconcile_handles_local_fallback_and_granular_system() {
    let base = SessionContextSnapshot {
        context_window: Some(100_000),
        ..SessionContextSnapshot::default()
    };
    let cases = [
        (
            "local-only fallback",
            SessionContextSnapshot {
                instructions_tokens: 2_000,
                skills_tokens: 1_000,
                mcp_index_tokens: 500,
                tool_schema_tokens: 3_000,
                compaction_summary_tokens: 1_500,
                user_tokens: 4_000,
                assistant_tokens: 6_000,
                tool_output_tokens: 1_500,
                reasoning_tokens: 500,
                attachment_tokens: 1_000,
                ..base.clone()
            },
            ReconciledSessionContext {
                instructions_tokens: 2_000,
                system_tokens: 3_500,
                estimated_used: 21_000,
                used: 21_000,
                is_provider_reported: false,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(79_000),
                window_overage: 0,
            },
        ),
        (
            "legacy system_tokens fallback when granular fields are zero",
            SessionContextSnapshot {
                system_tokens: 4_000,
                user_tokens: 6_000,
                ..base.clone()
            },
            ReconciledSessionContext {
                instructions_tokens: 4_000,
                system_tokens: 4_000,
                estimated_used: 10_000,
                used: 10_000,
                is_provider_reported: false,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(90_000),
                window_overage: 0,
            },
        ),
        (
            "granular system fields override stale system_tokens",
            SessionContextSnapshot {
                system_tokens: 9_000,
                instructions_tokens: 2_000,
                skills_tokens: 1_000,
                mcp_index_tokens: 500,
                ..base.clone()
            },
            ReconciledSessionContext {
                instructions_tokens: 2_000,
                system_tokens: 3_500,
                estimated_used: 3_500,
                used: 3_500,
                is_provider_reported: false,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(96_500),
                window_overage: 0,
            },
        ),
        (
            "skills-only granular breakdown overrides legacy system_tokens",
            SessionContextSnapshot {
                system_tokens: 5_000,
                skills_tokens: 1_500,
                ..base
            },
            ReconciledSessionContext {
                instructions_tokens: 0,
                system_tokens: 1_500,
                estimated_used: 1_500,
                used: 1_500,
                is_provider_reported: false,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(98_500),
                window_overage: 0,
            },
        ),
    ];

    for (label, snapshot, expected) in cases {
        assert_eq!(snapshot.reconcile(), expected, "case `{label}`");
    }
}

#[test]
fn session_context_reconcile_handles_unknown_window_and_overage() {
    let cases = [
        (
            "unknown window uses used as share_denom",
            SessionContextSnapshot {
                context_window: None,
                latest_context_tokens: 12_000,
                user_tokens: 10_000,
                ..SessionContextSnapshot::default()
            },
            ReconciledSessionContext {
                instructions_tokens: 0,
                system_tokens: 0,
                estimated_used: 10_000,
                used: 12_000,
                is_provider_reported: true,
                provider_delta: Some(ContextUsageDelta::Positive(2_000)),
                window: None,
                share_denom: 12_000,
                free: None,
                window_overage: 0,
            },
        ),
        (
            "zero window normalizes to None",
            SessionContextSnapshot {
                context_window: Some(0),
                user_tokens: 5_000,
                ..SessionContextSnapshot::default()
            },
            ReconciledSessionContext {
                instructions_tokens: 0,
                system_tokens: 0,
                estimated_used: 5_000,
                used: 5_000,
                is_provider_reported: false,
                provider_delta: None,
                window: None,
                share_denom: 5_000,
                free: None,
                window_overage: 0,
            },
        ),
        (
            "over-window usage reports zero free space and positive overage",
            SessionContextSnapshot {
                context_window: Some(100_000),
                latest_context_tokens: 125_000,
                instructions_tokens: 25_000,
                user_tokens: 100_000,
                ..SessionContextSnapshot::default()
            },
            ReconciledSessionContext {
                instructions_tokens: 25_000,
                system_tokens: 25_000,
                estimated_used: 125_000,
                used: 125_000,
                is_provider_reported: true,
                provider_delta: None,
                window: Some(100_000),
                share_denom: 100_000,
                free: Some(0),
                window_overage: 25_000,
            },
        ),
    ];

    for (label, snapshot, expected) in cases {
        assert_eq!(snapshot.reconcile(), expected, "case `{label}`");
    }
}

#[test]
fn hook_input_omits_unset_attribution_fields_and_round_trips_legacy_turn_end() {
    let bare = HookInput::turn_end("/tmp/workspace", 1);
    let encoded_bare = serde_json::to_value(&bare).expect("serialize bare HookInput");
    assert!(encoded_bare.get("is_subagent").is_none());
    assert!(encoded_bare.get("agent_profile").is_none());

    let legacy_decoded: HookInput = serde_json::from_value(json!({
        "event": "TurnEnd",
        "cwd": "/tmp/workspace",
        "turn": 1,
    }))
    .expect("deserialize legacy TurnEnd payload");
    assert_eq!(legacy_decoded.is_subagent, None);
    assert_eq!(legacy_decoded.agent_profile, None);

    let attributed = HookInput::turn_end("/tmp/workspace", 2)
        .with_is_subagent(true)
        .with_agent_profile(Some("reviewer".to_owned()));
    let encoded = serde_json::to_value(&attributed).expect("serialize attributed HookInput");
    assert_eq!(encoded.get("is_subagent"), Some(&json!(true)));
    assert_eq!(encoded.get("agent_profile"), Some(&json!("reviewer")));
    let decoded: HookInput =
        serde_json::from_value(encoded).expect("deserialize attributed HookInput");
    assert_eq!(decoded, attributed);
}

#[test]
fn task_rpc_params_round_trip_optional_session_id() {
    let output_legacy: TaskOutputParams = serde_json::from_value(json!({
        "task_id": "t1",
        "stream": "stdout",
        "chunk": "ok\n",
    }))
    .expect("deserialize legacy TaskOutputParams");
    assert_eq!(output_legacy.session_id, None);
    assert_eq!(output_legacy.stream, TaskOutputStream::Stdout);
    assert!(
        serde_json::to_value(&output_legacy)
            .expect("serialize TaskOutputParams")
            .get("session_id")
            .is_none()
    );

    let output_scoped = TaskOutputParams {
        session_id: Some("session-1".into()),
        ..output_legacy
    };
    let encoded_output =
        serde_json::to_value(&output_scoped).expect("serialize scoped TaskOutputParams");
    assert_eq!(encoded_output["session_id"], json!("session-1"));
    assert_eq!(
        serde_json::from_value::<TaskOutputParams>(encoded_output)
            .expect("roundtrip scoped TaskOutputParams"),
        output_scoped
    );

    let finished_legacy: TaskFinishedParams = serde_json::from_value(json!({
        "task_id": "t1",
        "state": "completed",
    }))
    .expect("deserialize legacy TaskFinishedParams");
    assert_eq!(finished_legacy.session_id, None);
    assert!(
        serde_json::to_value(&finished_legacy)
            .expect("serialize TaskFinishedParams")
            .get("session_id")
            .is_none()
    );
    let finished_scoped = TaskFinishedParams {
        state: TaskFinalState::Completed,
        session_id: Some("session-2".into()),
        ..finished_legacy
    };
    assert_eq!(
        serde_json::from_value::<TaskFinishedParams>(
            serde_json::to_value(&finished_scoped).expect("serialize scoped TaskFinishedParams"),
        )
        .expect("roundtrip scoped TaskFinishedParams"),
        finished_scoped
    );

    let cancel_legacy: TaskCancelParams = serde_json::from_value(json!({ "task_id": "t1" }))
        .expect("deserialize legacy TaskCancelParams");
    assert_eq!(cancel_legacy.session_id, None);
    assert!(
        serde_json::to_value(&cancel_legacy)
            .expect("serialize TaskCancelParams")
            .get("session_id")
            .is_none()
    );
    let cancel_scoped = TaskCancelParams {
        task_id: "t1".into(),
        session_id: Some("session-3".into()),
    };
    assert_eq!(
        serde_json::from_value::<TaskCancelParams>(
            serde_json::to_value(&cancel_scoped).expect("serialize scoped TaskCancelParams"),
        )
        .expect("roundtrip scoped TaskCancelParams"),
        cancel_scoped
    );
}

#[test]
fn wire_message_round_trips_all_blocks_and_defaults() {
    let message = WireMessage {
        role: WireRole::Assistant,
        content: vec![
            WireContentBlock::Text {
                text: "inspecting".into(),
            },
            WireContentBlock::Reasoning {
                text: "checking inputs".into(),
                signature: Some("sig-1".into()),
            },
            WireContentBlock::RedactedReasoning {
                data: "opaque".into(),
            },
            WireContentBlock::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: json!({ "path": "Cargo.toml" }),
                thought_signature: Some("sig-2".into()),
            },
            WireContentBlock::ToolResult {
                call_id: "call_1".into(),
                content: "ok".into(),
                is_error: false,
            },
            WireContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("inline.png".into()),
                source: Some(WireAttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                }),
            },
            WireContentBlock::Attachment {
                media_type: "application/pdf".into(),
                filename: Some("report.pdf".into()),
                source: Some(WireAttachmentSource::BlobRef {
                    sha256: "deadbeef".into(),
                    size_bytes: 512,
                }),
            },
            WireContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("shot.png".into()),
                source: Some(WireAttachmentSource::Omitted {
                    size_bytes: Some(4096),
                }),
            },
            WireContentBlock::Attachment {
                media_type: "application/octet-stream".into(),
                filename: None,
                source: Some(WireAttachmentSource::Omitted { size_bytes: None }),
            },
        ],
    };

    let encoded = serde_json::to_value(&message).expect("serialize WireMessage");
    assert_eq!(encoded["role"], json!("assistant"));
    assert!(encoded["content"][4].get("is_error").is_none());
    assert_eq!(encoded["content"][5]["source"]["kind"], json!("base64"));
    assert_eq!(encoded["content"][6]["source"]["kind"], json!("blob_ref"));
    assert_eq!(encoded["content"][7]["source"]["kind"], json!("omitted"));
    assert_eq!(encoded["content"][7]["source"]["size_bytes"], json!(4096));
    assert_eq!(
        encoded["content"][8]["source"],
        json!({ "kind": "omitted" })
    );
    let decoded: WireMessage = serde_json::from_value(encoded).expect("deserialize WireMessage");
    assert_eq!(decoded, message);

    let omitted_content: WireMessage =
        serde_json::from_value(json!({ "role": "user" })).expect("deserialize omitted content");
    assert_eq!(
        omitted_content,
        WireMessage {
            role: WireRole::User,
            content: Vec::new(),
        }
    );
}

#[test]
fn wire_message_skips_unknown_block_variants_and_rejects_non_array_content() {
    let tolerant: WireMessage = serde_json::from_value(json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "hello" },
            { "type": "future_citation", "url": "https://example.com" },
            { "type": "attachment", "media_type": "application/pdf" }
        ]
    }))
    .expect("unknown WireContentBlock variants should be skipped");
    assert_eq!(
        tolerant,
        WireMessage {
            role: WireRole::User,
            content: vec![
                WireContentBlock::Text {
                    text: "hello".into(),
                },
                WireContentBlock::Attachment {
                    media_type: "application/pdf".into(),
                    filename: None,
                    source: None,
                },
            ],
        }
    );

    assert!(
        serde_json::from_value::<WireMessage>(json!({
            "role": "user",
            "content": "not-an-array"
        }))
        .is_err()
    );
}

#[test]
fn stats_summary_capability_and_params_roundtrip() {
    assert_eq!(METHOD_STATS_SUMMARY, "stats/summary");

    let caps = PluginCapabilities {
        stats_summary: true,
        ..PluginCapabilities::default()
    };
    assert!(!caps.is_empty());
    let caps_json = serde_json::to_value(&caps).expect("serialize capabilities");
    assert_eq!(caps_json, json!({ "stats_summary": true }));
    let decoded_caps: PluginCapabilities =
        serde_json::from_value(caps_json).expect("deserialize capabilities");
    assert_eq!(decoded_caps, caps);

    for (window, wire) in [
        (StatsWindow::Today, "today"),
        (StatsWindow::Days7, "7d"),
        (StatsWindow::Days30, "30d"),
        (StatsWindow::All, "all"),
    ] {
        let encoded = serde_json::to_value(window).expect("serialize StatsWindow");
        assert_eq!(encoded, json!(wire));
        let decoded: StatsWindow =
            serde_json::from_value(encoded).expect("deserialize StatsWindow");
        assert_eq!(decoded, window);
    }

    let default_params: StatsSummaryParams =
        serde_json::from_value(json!({})).expect("deserialize default StatsSummaryParams");
    assert_eq!(default_params, StatsSummaryParams::default());
    assert_eq!(default_params.window, StatsWindow::Today);
    assert_eq!(
        serde_json::to_value(&default_params).expect("serialize default StatsSummaryParams"),
        json!({ "window": "today" })
    );

    let filtered_params = StatsSummaryParams {
        window: StatsWindow::Days7,
        session_id: Some("session-1".to_owned()),
        project_root: Some("/workspace/repo".to_owned()),
    };
    let filtered_json =
        serde_json::to_value(&filtered_params).expect("serialize filtered StatsSummaryParams");
    assert_eq!(
        filtered_json,
        json!({
            "window": "7d",
            "session_id": "session-1",
            "project_root": "/workspace/repo"
        })
    );
    let filtered_roundtrip: StatsSummaryParams =
        serde_json::from_value(filtered_json).expect("deserialize filtered StatsSummaryParams");
    assert_eq!(filtered_roundtrip, filtered_params);
}

#[test]
fn stats_summary_result_roundtrips_full_and_minimal() {
    let full = StatsSummaryResult {
        window: StatsWindow::Today,
        date: Some("2026-04-12".to_owned()),
        turns: 12,
        cost_usd: Some(4.25),
        input_tokens: 15_000,
        output_tokens: 3_200,
        resets_at_ms: Some(1_776_038_400_000),
    };
    let full_json = serde_json::to_value(&full).expect("serialize full StatsSummaryResult");
    assert_eq!(
        full_json,
        json!({
            "window": "today",
            "date": "2026-04-12",
            "turns": 12,
            "cost_usd": 4.25,
            "input_tokens": 15_000,
            "output_tokens": 3_200,
            "resets_at_ms": 1_776_038_400_000i64
        })
    );
    let full_roundtrip: StatsSummaryResult =
        serde_json::from_value(full_json).expect("deserialize full StatsSummaryResult");
    assert_eq!(full_roundtrip, full);

    let minimal: StatsSummaryResult = serde_json::from_value(json!({
        "window": "30d",
        "turns": 3,
        "input_tokens": 400,
        "output_tokens": 120
    }))
    .expect("deserialize minimal StatsSummaryResult");
    assert_eq!(
        minimal,
        StatsSummaryResult {
            window: StatsWindow::Days30,
            date: None,
            turns: 3,
            cost_usd: None,
            input_tokens: 400,
            output_tokens: 120,
            resets_at_ms: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&minimal).expect("serialize minimal StatsSummaryResult"),
        json!({
            "window": "30d",
            "turns": 3,
            "input_tokens": 400,
            "output_tokens": 120
        })
    );
}

#[test]
fn standing_state_notice_and_enqueue_prompt_parse_and_roundtrip() {
    assert_eq!(
        HostRequest::parse(HOST_METHOD_STANDING_STATE, json!({ "active_count": 2 }))
            .expect("parse standing_state"),
        Some(HostRequest::StandingState(HostStandingStateParams {
            active_count: 2,
        }))
    );

    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_NOTICE,
            json!({
                "key": "goal",
                "message": "Evaluating goal...",
                "started_at_ms": 1_776_038_400_000i64,
                "severity": "accent"
            }),
        )
        .expect("parse notice"),
        Some(HostRequest::Notice(HostNoticeParams {
            key: "goal".to_owned(),
            message: Some("Evaluating goal...".to_owned()),
            started_at_ms: Some(1_776_038_400_000),
            severity: PluginNoticeSeverity::Accent,
        }))
    );

    let cleared_notice: HostNoticeParams =
        serde_json::from_value(json!({ "key": "goal" })).expect("deserialize cleared notice");
    assert_eq!(
        cleared_notice,
        HostNoticeParams {
            key: "goal".to_owned(),
            message: None,
            started_at_ms: None,
            severity: PluginNoticeSeverity::Info,
        }
    );

    assert_eq!(
        HostRequest::parse(
            HOST_METHOD_ENQUEUE_PROMPT,
            json!({
                "prompt": "Check build status",
                "session_id": "session-1",
                "source": "schedule"
            }),
        )
        .expect("parse enqueue_prompt"),
        Some(HostRequest::EnqueuePrompt(HostEnqueuePromptParams {
            prompt: "Check build status".to_owned(),
            session_id: Some("session-1".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: true,
        }))
    );

    let result = HostEnqueuePromptResult {
        accepted: true,
        delivery: EnqueueDelivery::QueuedSteering,
    };
    let encoded = serde_json::to_value(result).expect("serialize enqueue result");
    assert_eq!(
        encoded,
        json!({
            "accepted": true,
            "delivery": "queued_steering"
        })
    );
    let decoded: HostEnqueuePromptResult =
        serde_json::from_value(encoded).expect("deserialize enqueue result");
    assert_eq!(decoded, result);

    let caps = HostCapabilities::v1_default();
    assert!(
        caps.host_callbacks
            .iter()
            .any(|m| m == HOST_METHOD_STANDING_STATE)
    );
    assert!(caps.host_callbacks.iter().any(|m| m == HOST_METHOD_NOTICE));
    assert!(
        caps.host_callbacks
            .iter()
            .any(|m| m == HOST_METHOD_ENQUEUE_PROMPT)
    );
}

#[test]
fn legacy_v1_payloads_deserialize_without_new_optional_fields() {
    let hook_input: HookInput = serde_json::from_value(json!({
        "event": "Stop",
        "cwd": "/workspace",
        "last_assistant_message": "Done."
    }))
    .expect("deserialize legacy Stop HookInput");
    assert_eq!(hook_input.event, HookEvent::Stop);
    assert_eq!(hook_input.prompt, None);
    assert_eq!(hook_input.recent_messages, Vec::new());

    let serialized_hook = serde_json::to_value(&hook_input).expect("serialize legacy HookInput");
    assert!(serialized_hook.get("recent_messages").is_none());

    let caps: PluginCapabilities =
        serde_json::from_value(json!({ "cancellation": true })).expect("deserialize legacy caps");
    assert!(caps.cancellation);
    assert!(!caps.standing_hooks);
    assert!(!caps.is_empty());

    let standing_only = PluginCapabilities {
        standing_hooks: true,
        ..PluginCapabilities::default()
    };
    assert!(!standing_only.is_empty());
    assert_eq!(
        serde_json::to_value(&standing_only).expect("serialize standing_hooks cap"),
        json!({ "standing_hooks": true })
    );
}
