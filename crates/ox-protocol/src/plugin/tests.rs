use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use ox_jsonrpc::INVALID_PARAMS;
use serde_json::{Value, json};

use super::{
    AuthResolveResult, ContextUsageDelta, DEFAULT_PLUGIN_TIMEOUT_MS, HOST_METHOD_ASK_PERMISSION,
    HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT, HOST_METHOD_ENQUEUE_PROMPT,
    HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_COMMANDS, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
    HOST_METHOD_NOTICE, HOST_METHOD_SELECT, HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE,
    HookInput, HookSpecificOutput, HostAskPermissionParams, HostCapabilities, HostCompleteParams,
    HostEnqueuePromptParams, HostInvokeToolParams, HostListCommandsParams, HostListPeersParams,
    HostLogLevel, HostLogParams, HostNoticeParams, HostRequest, HostSelectItem, HostSelectParams,
    HostSelectResult, HostSendMessageParams, HostStandingStateParams, InitializeParams,
    METHOD_PROMPT_SUGGEST, PROTOCOL_VERSION, PluginCapabilities, PluginCommand,
    PluginCommandOutput, PluginCommandOutputMode, PluginConfig, PluginDiagnostic,
    PluginDiagnosticStatus, PluginHint, PluginManifest, PluginNoticeSeverity, PluginServiceState,
    PromptSectionsParams, PromptSectionsResult, PromptSuggestParams, PromptSuggestResult,
    ProviderWireHints, ReasoningEffort, ReconciledSessionContext, SessionContextSnapshot,
    SessionMode, ToolCallParams, ToolCallResult, WireContentBlock, WireMessage, WireRole,
};

#[test]
fn auth_resolve_result_debug_redacts_token_and_header_values() {
    let mut headers = BTreeMap::new();
    _ = headers.insert("X-Account-Id".into(), "acct-secret-value".into());
    _ = headers.insert("X-Session-Secret".into(), "hdr-secret-value".into());

    let result = AuthResolveResult {
        token: Some("tok-secret-value".into()),
        headers,
        base_url: Some("https://api.example.com/v1".into()),
        expires_at: Some(1_800_000_000),
        wire_hints: Some(ProviderWireHints {
            omit_max_output_tokens: true,
            require_instructions: false,
        }),
    };

    let formatted = format!("{result:?}");

    assert!(!formatted.contains("tok-secret-value"));
    assert!(!formatted.contains("acct-secret-value"));
    assert!(!formatted.contains("hdr-secret-value"));
    assert!(formatted.contains("token: Some(\"<redacted>\")"));
    assert!(formatted.contains("\"X-Account-Id\": \"<redacted>\""));
    assert!(formatted.contains("\"X-Session-Secret\": \"<redacted>\""));
    assert!(formatted.contains("https://api.example.com/v1"));
    assert!(formatted.contains("1800000000"));
    assert!(formatted.contains("omit_max_output_tokens: true"));
    assert!(formatted.contains("require_instructions: false"));

    let empty = AuthResolveResult::default();
    let empty_formatted = format!("{empty:?}");
    assert!(empty_formatted.contains("token: None"));
    assert!(empty_formatted.contains("headers: {}"));
}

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
    let cases = [
        (
            HOST_METHOD_LOG,
            json!({ "level": "warn", "message": "heads up" }),
            Some(HostRequest::Log(HostLogParams {
                level: HostLogLevel::Warn,
                message: "heads up".into(),
                target: None,
            })),
        ),
        (
            HOST_METHOD_ASK_PERMISSION,
            json!({ "tool_name": "bash", "arguments": { "cmd": "ls" }, "reason": "inspect" }),
            Some(HostRequest::AskPermission(HostAskPermissionParams {
                tool_name: "bash".into(),
                arguments: json!({ "cmd": "ls" }),
                reason: Some("inspect".into()),
                session_id: None,
            })),
        ),
        (
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "read", "arguments": { "path": "a.rs" } }),
            Some(HostRequest::InvokeTool(HostInvokeToolParams {
                name: "read".into(),
                arguments: json!({ "path": "a.rs" }),
                session_id: None,
            })),
        ),
        (
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "summarize", "max_tokens": 64 }),
            Some(HostRequest::Complete(HostCompleteParams {
                prompt: "summarize".into(),
                system: None,
                model: None,
                profile: None,
                reasoning_effort: None,
                max_tokens: Some(64),
                session_id: None,
                timeout_ms: None,
            })),
        ),
        (
            HOST_METHOD_EMIT_HINT,
            json!({ "id": "h1", "text": "tip" }),
            Some(HostRequest::EmitHint(PluginHint {
                id: "h1".into(),
                text: "tip".into(),
                priority: 0,
            })),
        ),
        (
            HOST_METHOD_STANDING_STATE,
            json!({ "active_count": 2 }),
            Some(HostRequest::StandingState(HostStandingStateParams {
                active_count: 2,
            })),
        ),
        (
            HOST_METHOD_NOTICE,
            json!({
                "key": "goal",
                "message": "Evaluating goal...",
                "started_at_ms": 1_776_038_400_000i64,
                "severity": "accent"
            }),
            Some(HostRequest::Notice(HostNoticeParams {
                key: "goal".to_owned(),
                message: Some("Evaluating goal...".to_owned()),
                started_at_ms: Some(1_776_038_400_000),
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            })),
        ),
        (
            HOST_METHOD_ENQUEUE_PROMPT,
            json!({
                "prompt": "Check build status",
                "session_id": "session-1",
                "source": "schedule"
            }),
            Some(HostRequest::EnqueuePrompt(HostEnqueuePromptParams {
                prompt: "Check build status".to_owned(),
                session_id: Some("session-1".to_owned()),
                source: Some("schedule".to_owned()),
                wake_if_idle: true,
                steer_if_busy: true,
            })),
        ),
        ("custom/unknown", json!({}), None),
    ];

    for (method, params, expected) in cases {
        assert_eq!(
            HostRequest::parse(method, params).expect("parse host request"),
            expected,
            "method `{method}`"
        );
    }
}

#[test]
fn host_capabilities_v1_default_stays_in_sync_with_host_request_parse() {
    let advertised = HostCapabilities::v1_default().host_callbacks;
    let unique: std::collections::BTreeSet<&str> = advertised.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        advertised.len(),
        "HostCapabilities::v1_default().host_callbacks must not contain duplicates"
    );

    let known_methods = [
        HOST_METHOD_ASK_PERMISSION,
        HOST_METHOD_COMPLETE,
        HOST_METHOD_EMIT_HINT,
        HOST_METHOD_ENQUEUE_PROMPT,
        HOST_METHOD_INVOKE_TOOL,
        HOST_METHOD_LIST_COMMANDS,
        HOST_METHOD_LIST_PEERS,
        HOST_METHOD_LOG,
        HOST_METHOD_NOTICE,
        HOST_METHOD_SELECT,
        HOST_METHOD_SEND_MESSAGE,
        HOST_METHOD_STANDING_STATE,
    ];
    let expected: std::collections::BTreeSet<&str> = known_methods.into_iter().collect();
    assert_eq!(
        unique, expected,
        "HostCapabilities::v1_default().host_callbacks drifted from HOST_METHOD_* constants"
    );

    for method in &advertised {
        let err = HostRequest::parse(method, json!(123))
            .expect_err("every advertised host callback must be recognized by HostRequest::parse");
        assert_eq!(
            err.code, INVALID_PARAMS,
            "advertised callback `{method}` should fail param parsing rather than return Ok(None)"
        );
    }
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
        PluginCapabilities {
            provider_auth: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            prompt_suggest: true,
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
fn plugin_diagnostic_status_and_manifest_wire_compatibility() {
    let parsed_status: PluginDiagnosticStatus =
        serde_json::from_value(json!("degraded")).expect("deserialize unknown status");
    assert_eq!(parsed_status, PluginDiagnosticStatus::Unknown);

    let tolerant: PluginDiagnostic = serde_json::from_value(json!({
        "name": "policy",
        "status": "pass",
        "summary": "2 active guard rule(s)",
        "_future_field": { "extra": true }
    }))
    .expect("PluginDiagnostic must ignore unknown fields");
    assert_eq!(
        tolerant,
        PluginDiagnostic {
            name: "policy".to_owned(),
            status: PluginDiagnosticStatus::Pass,
            summary: "2 active guard rule(s)".to_owned(),
            details: Vec::new(),
        }
    );

    let empty_manifest = PluginManifest::new("demo", "0.1.0");
    let empty_json = serde_json::to_value(&empty_manifest).expect("serialize empty manifest");
    assert!(
        empty_json.get("diagnostics").is_none(),
        "empty diagnostics must be omitted from PluginManifest JSON: {empty_json}"
    );

    let populated_manifest = PluginManifest {
        diagnostics: vec![tolerant],
        ..empty_manifest
    };
    let populated_json =
        serde_json::to_value(&populated_manifest).expect("serialize populated manifest");
    assert_eq!(populated_json["diagnostics"][0]["name"], "policy");
    assert_eq!(populated_json["diagnostics"][0]["status"], "pass");
    assert!(populated_json["diagnostics"][0].get("details").is_none());
}

#[test]
fn reasoning_effort_display_and_from_str_round_trip() {
    for &effort in ReasoningEffort::ALL {
        let label = effort.to_string();
        assert_eq!(
            ReasoningEffort::from_str(&label).expect("parse effort"),
            effort
        );
        let upper = label.to_ascii_uppercase();
        assert_eq!(
            ReasoningEffort::from_str(&format!("  {upper}  "))
                .expect("parse padded uppercase effort"),
            effort
        );
    }

    let err = ReasoningEffort::from_str("turbo").expect_err("unknown effort must fail");
    assert!(err.contains("invalid reasoning effort `turbo`"));
}

#[test]
fn session_mode_defaults_cycling_and_from_str() {
    assert_eq!(SessionMode::default(), SessionMode::Manual);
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
        let upper = label.to_ascii_uppercase();
        assert_eq!(
            SessionMode::from_str(&format!("  {upper}  ")).expect("parse padded uppercase mode"),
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
fn context_tag_and_inline_trigger_wire_fields_omit_defaults_and_round_trip() {
    let empty_prompt_params = PromptSectionsParams::default();
    let empty_prompt_params_json = serde_json::to_value(&empty_prompt_params).expect("serialize");
    assert!(empty_prompt_params_json.get("pinned_context").is_none());

    let prompt_params = PromptSectionsParams {
        pinned_context: vec!["rust".to_owned()],
        ..PromptSectionsParams::default()
    };
    let round_tripped_params: PromptSectionsParams =
        serde_json::from_value(serde_json::to_value(&prompt_params).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_params, prompt_params);

    let empty_prompt_result = PromptSectionsResult::default();
    assert!(
        serde_json::to_value(&empty_prompt_result)
            .expect("serialize")
            .get("context_tags")
            .is_none()
    );
    let prompt_result = PromptSectionsResult {
        sections: Vec::new(),
        context_tags: vec!["skill:rust".to_owned()],
    };
    let round_tripped_result: PromptSectionsResult =
        serde_json::from_value(serde_json::to_value(&prompt_result).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_result, prompt_result);

    let empty_tool_result = ToolCallResult {
        content: "ok".to_owned(),
        is_error: false,
        display: None,
        file_changes: Vec::new(),
        context_tags: Vec::new(),
    };
    assert!(
        serde_json::to_value(&empty_tool_result)
            .expect("serialize")
            .get("context_tags")
            .is_none()
    );
    let tagged_tool_result = ToolCallResult {
        context_tags: vec!["skill:rust".to_owned()],
        ..empty_tool_result
    };
    let round_tripped_tool: ToolCallResult =
        serde_json::from_value(serde_json::to_value(&tagged_tool_result).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_tool, tagged_tool_result);
}

#[test]
fn hook_and_command_context_tag_wire_fields_omit_defaults_and_round_trip() {
    let bare_hook = HookInput::pre_compact("/tmp", None, None, None);
    let bare_hook_json = serde_json::to_value(&bare_hook).expect("serialize");
    assert!(bare_hook_json.get("active_context_tags").is_none());
    assert!(bare_hook_json.get("pinned_context").is_none());

    let populated_hook = bare_hook
        .with_active_context_tags(vec!["skill:rust".to_owned()])
        .with_pinned_context(vec!["rust".to_owned()]);
    let round_tripped_hook: HookInput =
        serde_json::from_value(serde_json::to_value(&populated_hook).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_hook, populated_hook);

    let empty_specific = HookSpecificOutput::default();
    let empty_specific_json = serde_json::to_value(&empty_specific).expect("serialize");
    assert!(empty_specific_json.get("contextTags").is_none());
    assert!(empty_specific_json.get("preservedContext").is_none());
    assert!(empty_specific_json.get("preservedContextTags").is_none());

    let specific = HookSpecificOutput {
        context_tags: vec!["skill:rust".to_owned()],
        preserved_context: Some("<active-skills>...</active-skills>".to_owned()),
        preserved_context_tags: vec!["skill:rust".to_owned()],
        ..HookSpecificOutput::default()
    };
    let specific_json = serde_json::to_value(&specific).expect("serialize");
    assert_eq!(specific_json["contextTags"], json!(["skill:rust"]));
    assert_eq!(
        specific_json["preservedContext"],
        json!("<active-skills>...</active-skills>")
    );
    assert_eq!(specific_json["preservedContextTags"], json!(["skill:rust"]));
    let round_tripped_specific: HookSpecificOutput =
        serde_json::from_value(specific_json).expect("deserialize");
    assert_eq!(round_tripped_specific, specific);

    let plain_cmd = PluginCommand {
        name: "skills".to_owned(),
        description: "List skills".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    };
    assert!(
        serde_json::to_value(&plain_cmd)
            .expect("serialize")
            .get("inline_trigger")
            .is_none()
    );
    let inline_cmd = PluginCommand {
        inline_trigger: Some("$".to_owned()),
        ..plain_cmd
    };
    let round_tripped_cmd: PluginCommand =
        serde_json::from_value(serde_json::to_value(&inline_cmd).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_cmd, inline_cmd);

    let plain_out = PluginCommandOutput {
        content: "body".to_owned(),
        description: None,
        mode: PluginCommandOutputMode::Prompt,
        view: None,
        manifest: None,
        context_tags: Vec::new(),
    };
    assert!(
        serde_json::to_value(&plain_out)
            .expect("serialize")
            .get("context_tags")
            .is_none()
    );
    let tagged_out = PluginCommandOutput {
        context_tags: vec!["skill:rust".to_owned()],
        ..plain_out
    };
    let round_tripped_out: PluginCommandOutput =
        serde_json::from_value(serde_json::to_value(&tagged_out).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped_out, tagged_out);
}

#[test]
fn prompt_suggest_wire_types_round_trip_and_omit_defaults() {
    assert_eq!(METHOD_PROMPT_SUGGEST, "prompt/suggest");

    let minimal_caps = PluginCapabilities::default();
    assert_eq!(serde_json::to_value(&minimal_caps).unwrap(), json!({}));

    let suggest_caps = PluginCapabilities {
        prompt_suggest: true,
        ..PluginCapabilities::default()
    };
    assert_eq!(
        serde_json::to_value(&suggest_caps).unwrap(),
        json!({ "prompt_suggest": true })
    );

    let minimal_params = PromptSuggestParams {
        draft: "cargo ".into(),
        cursor: 6,
        cwd: None,
        session_id: None,
    };
    assert_eq!(
        serde_json::to_value(&minimal_params).unwrap(),
        json!({ "draft": "cargo ", "cursor": 6 })
    );

    let full_params = PromptSuggestParams {
        draft: "cargo test".into(),
        cursor: 10,
        cwd: Some(PathBuf::from("/home/u/src/app")),
        session_id: Some("session-1".into()),
    };
    let encoded_params = serde_json::to_value(&full_params).unwrap();
    let decoded_params: PromptSuggestParams = serde_json::from_value(encoded_params).unwrap();
    assert_eq!(decoded_params, full_params);

    let empty_result = PromptSuggestResult { suggestion: None };
    assert_eq!(serde_json::to_value(&empty_result).unwrap(), json!({}));

    let filled_result = PromptSuggestResult {
        suggestion: Some("--workspace".into()),
    };
    let encoded_result = serde_json::to_value(&filled_result).unwrap();
    assert_eq!(encoded_result, json!({ "suggestion": "--workspace" }));
    let decoded_result: PromptSuggestResult = serde_json::from_value(encoded_result).unwrap();
    assert_eq!(decoded_result, filled_result);
}

#[test]
fn host_request_parse_handles_select_and_list_commands() {
    let select = HostRequest::parse(
        HOST_METHOD_SELECT,
        json!({
            "title": "Command Palette",
            "placeholder": "Type to filter...",
            "items": [{
                "id": "cmd:compact",
                "label": "/compact",
                "description": "Summarize earlier turns",
                "group": "Commands"
            }],
            "allow_custom": true
        }),
    )
    .expect("parse host/select");
    assert_eq!(
        select,
        Some(HostRequest::Select(HostSelectParams {
            title: "Command Palette".to_owned(),
            placeholder: Some("Type to filter...".to_owned()),
            items: vec![HostSelectItem {
                id: "cmd:compact".to_owned(),
                label: "/compact".to_owned(),
                description: Some("Summarize earlier turns".to_owned()),
                shortcut: None,
                group: Some("Commands".to_owned()),
            }],
            allow_custom: true,
            session_id: None,
        }))
    );

    assert_eq!(
        HostRequest::parse(HOST_METHOD_LIST_COMMANDS, json!({})).expect("parse empty object"),
        Some(HostRequest::ListCommands(HostListCommandsParams::default()))
    );
    assert_eq!(
        HostRequest::parse(HOST_METHOD_LIST_COMMANDS, Value::Null).expect("parse null"),
        Some(HostRequest::ListCommands(HostListCommandsParams::default()))
    );
}

#[test]
fn plugin_command_output_mode_new_variants_and_host_select_result_roundtrip() {
    for (mode, wire) in [
        (PluginCommandOutputMode::Command, json!("command")),
        (PluginCommandOutputMode::Action, json!("action")),
        (PluginCommandOutputMode::None, json!("none")),
    ] {
        assert_eq!(serde_json::to_value(mode).expect("serialize mode"), wire);
        assert_eq!(
            serde_json::from_value::<PluginCommandOutputMode>(wire).expect("deserialize mode"),
            mode
        );
    }

    let unsupported = HostSelectResult::unsupported();
    let wire = serde_json::to_value(&unsupported).expect("serialize unsupported");
    assert_eq!(wire, json!({ "cancelled": true, "unsupported": true }));
    assert_eq!(
        serde_json::from_value::<HostSelectResult>(wire).expect("deserialize unsupported"),
        unsupported
    );
}
