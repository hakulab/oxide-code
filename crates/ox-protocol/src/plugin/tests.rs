use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use ox_jsonrpc::INVALID_PARAMS;
use serde_json::{Value, json};

use super::{
    DEFAULT_PLUGIN_TIMEOUT_MS, FileChangeSnapshot, HOST_METHOD_ASK_PERMISSION,
    HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS,
    HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE, HostAskPermissionParams, HostCompleteParams,
    HostCompleteResult, HostInvokeToolParams, HostListPeersParams, HostLogLevel, HostLogParams,
    HostRequest, HostSendMessageParams, InitializeParams, PROTOCOL_VERSION, PluginCapabilities,
    PluginConfig, PluginHint, ReasoningEffort, SessionMode, ToolCallParams, ToolCallResult,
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
            service_restart: true,
            ..PluginCapabilities::default()
        },
        PluginCapabilities {
            permission_classifier: true,
            ..PluginCapabilities::default()
        },
    ] {
        assert!(!caps.is_empty(), "{caps:?} should not be empty");
    }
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
