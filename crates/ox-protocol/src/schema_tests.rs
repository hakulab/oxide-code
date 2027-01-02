use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::display::{DisplayBlock, DisplayField, ToolDisplay};
use crate::plugin::{
    AttachmentConvertParams, AttachmentConvertResult, AuthAccountParams, AuthChallengeParams,
    AuthLoginParams, AuthLoginResult, AuthLogoutResult, AuthResolveParams, AuthResolveResult,
    AuthStatusResult, CancelRequestParams, CommandInvokeParams, CommandListResult,
    CompactionRpcParams, CompactionRpcResult, EnqueueDelivery, FileChangeSnapshot, HookErrorPolicy,
    HookEvent, HookInput, HookSpecificOutput, HookUsage, HostActionInfo, HostAskPermissionParams,
    HostAskPermissionResult, HostCapabilities, HostCommandInfo, HostCompleteParams,
    HostCompleteResult, HostEmitHintResult, HostEnqueuePromptParams, HostEnqueuePromptResult,
    HostInvokeToolParams, HostInvokeToolResult, HostListCommandsParams, HostListCommandsResult,
    HostListPeersParams, HostListPeersResult, HostLogLevel, HostLogParams, HostNoticeParams,
    HostSelectItem, HostSelectParams, HostSelectResult, HostSendMessageParams,
    HostSendMessageResult, HostStandingStateParams, InitializeParams, InputModality,
    NegotiatedProtocol, PROTOCOL_VERSION, PeerSessionInfo, PermissionDecision, PermissionHookStage,
    PluginCapabilities, PluginCommand, PluginCommandArg, PluginCommandContext, PluginCommandOutput,
    PluginCommandOutputMode, PluginConfig, PluginDiagnostic, PluginDiagnosticStatus, PluginHint,
    PluginHookResult, PluginHookSubscription, PluginManifest, PluginNoticeSeverity,
    PluginServiceState, PluginServiceStatus, PromptSection, PromptSectionsParams,
    PromptSectionsResult, PromptSuggestParams, PromptSuggestResult, PromptWaitKind,
    ProtocolVersionMismatch, ProviderWireHints, ReasoningEffort, SUPPORTED_PROTOCOL_VERSIONS,
    ServiceRestartParams, ServiceRestartResult, SessionContextSnapshot, SessionMode,
    StatsSummaryParams, StatsSummaryResult, StatsWindow, TaskCancelParams, TaskCancelResult,
    TaskDetachParams, TaskDetachResult, TaskFinalState, TaskFinishedParams, TaskOutputParams,
    TaskOutputStream, TaskStartedParams, ToolCallParams, ToolCallResult, ToolDefinition,
    WireAttachmentSource, WireContentBlock, WireMessage, WireRole, negotiate_protocol,
};
use crate::sandbox::{LinuxSandboxBackend, SandboxSpec};
use crate::tui::{
    AnsiPalette, ContextInput, GlyphsInput, HitRegionAction, ModelInput, PluginThemeInput,
    PluginViewPayload, RenderContextInput, StatusLineInput, StatusLineOutput, SurfaceHitRegion,
    ThemeInput, ThemeStyle, TranscriptViewHintsInput, TranscriptViewMode, ViewFilter, ViewTab,
};

#[test]
fn wire_schema_matches_golden() {
    let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/v1/wire-schema.json");
    let current = current_v1_wire_schema();
    let update = std::env::var_os("UPDATE_WIRE_SCHEMA").is_some();

    let golden_display = golden_path.display();
    if !golden_path.exists() {
        assert!(
            update,
            "missing golden wire schema at {golden_display}. Re-run with UPDATE_WIRE_SCHEMA=1 to generate it."
        );
        if let Some(parent) = golden_path.parent() {
            std::fs::create_dir_all(parent).expect("create schemas/v1 directory");
        }
        let serialized = serde_json::to_string_pretty(&current).expect("format schema");
        let formatted = format!("{serialized}\n");
        std::fs::write(&golden_path, formatted).expect("write golden schema");
        return;
    }

    let raw_golden = std::fs::read_to_string(&golden_path).expect("read golden wire schema");
    let golden: Value = serde_json::from_str(&raw_golden).expect("parse golden wire schema");

    if current != golden {
        if update {
            let serialized = serde_json::to_string_pretty(&current).expect("format updated schema");
            let formatted = format!("{serialized}\n");
            std::fs::write(&golden_path, formatted).expect("update golden schema");
            return;
        }
        panic!(
            "v1 wire schema drifted from {golden_display}. Re-run with UPDATE_WIRE_SCHEMA=1 to refresh the golden file if intentional."
        );
    }
}

#[test]
fn negotiate_protocol_handles_explicit_supported_and_mismatches() {
    let base_manifest = |protocol_version: Option<u32>, supported: Vec<u32>| PluginManifest {
        protocol_version,
        supported_protocol_versions: supported,
        capabilities: PluginCapabilities {
            cancellation: true,
            dynamic_prompt_sections: true,
            ..PluginCapabilities::default()
        },
        ..PluginManifest::new("demo", "0.1.0")
    };

    let explicit_ok = base_manifest(Some(1), vec![1, 2]);
    assert_eq!(
        negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, &explicit_ok),
        Ok(NegotiatedProtocol {
            version: 1,
            capabilities: explicit_ok.capabilities.clone(),
        })
    );

    let explicit_err = base_manifest(Some(2), vec![1, 2]);
    assert_eq!(
        negotiate_protocol(&[1], &explicit_err),
        Err(ProtocolVersionMismatch {
            host_versions: vec![1],
            plugin_versions: vec![2],
        })
    );
    assert!(
        negotiate_protocol(&[1], &explicit_err)
            .unwrap_err()
            .to_string()
            .contains("incompatible plugin protocol version")
    );

    let multi_ok = base_manifest(None, vec![1, 2, 3]);
    assert_eq!(
        negotiate_protocol(&[1, 2], &multi_ok),
        Ok(NegotiatedProtocol {
            version: 2,
            capabilities: multi_ok.capabilities.clone(),
        })
    );

    let multi_err = base_manifest(None, vec![2, 3]);
    assert_eq!(
        negotiate_protocol(&[1], &multi_err),
        Err(ProtocolVersionMismatch {
            host_versions: vec![1],
            plugin_versions: vec![2, 3],
        })
    );

    let versionless = base_manifest(None, Vec::new());
    let versionless_err = negotiate_protocol(&[PROTOCOL_VERSION], &versionless)
        .expect_err("versionless manifest must be rejected");
    assert_eq!(
        versionless_err,
        ProtocolVersionMismatch {
            host_versions: vec![PROTOCOL_VERSION],
            plugin_versions: Vec::new(),
        }
    );
    assert!(
        versionless_err
            .to_string()
            .contains("advertised no protocol versions"),
        "unexpected mismatch display: {versionless_err}"
    );
}

#[test]
fn v1_wire_types_tolerate_unknown_fields() {
    fn assert_open(path: &str, node: &Value) {
        match node {
            Value::Object(map) => {
                assert_ne!(
                    map.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "wire schema node `{path}` forbids unknown fields (`additionalProperties: false`)"
                );
                for (key, value) in map {
                    assert_open(&format!("{path}.{key}"), value);
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    assert_open(&format!("{path}[{idx}]"), item);
                }
            }
            _ => {}
        }
    }

    assert_open("$", &current_v1_wire_schema());

    assert_tolerates_unknown::<PluginManifest>(
        "PluginManifest",
        json!({ "name": "demo", "version": "0.1.0" }),
    );
    assert_tolerates_unknown::<PromptSuggestParams>(
        "PromptSuggestParams",
        json!({ "draft": "cargo ", "cursor": 6 }),
    );
    assert_tolerates_unknown::<PromptSuggestResult>(
        "PromptSuggestResult",
        json!({ "suggestion": "test" }),
    );
    assert_tolerates_unknown::<StatusLineInput>(
        "StatusLineInput",
        json!({ "model": { "id": "test-model" }, "context": { "used_tokens": 0 } }),
    );
    assert_tolerates_unknown::<HostSelectParams>(
        "HostSelectParams",
        json!({ "title": "Pick", "items": [{ "id": "a", "label": "Alpha" }] }),
    );
    assert_tolerates_unknown::<HostSelectItem>(
        "HostSelectItem",
        json!({ "id": "a", "label": "Alpha" }),
    );
    assert_tolerates_unknown::<HostSelectResult>(
        "HostSelectResult",
        json!({ "selected_id": "a", "cancelled": false }),
    );
    assert_tolerates_unknown::<HostListCommandsParams>("HostListCommandsParams", json!({}));
    assert_tolerates_unknown::<HostListCommandsResult>(
        "HostListCommandsResult",
        json!({ "commands": [], "actions": [] }),
    );
    assert_tolerates_unknown::<HostCommandInfo>(
        "HostCommandInfo",
        json!({ "name": "compact", "description": "Compact", "source": "built_in" }),
    );
    assert_tolerates_unknown::<HostActionInfo>(
        "HostActionInfo",
        json!({ "id": "toggle-expand", "description": "Toggle expand" }),
    );
}

fn current_v1_wire_schema() -> Value {
    let mut schemas = BTreeMap::new();

    insert_plugin_schemas(&mut schemas);
    insert_display_and_sandbox_schemas(&mut schemas);
    insert_tui_schemas(&mut schemas);

    serde_json::to_value(schemas).expect("serialize v1 schema map")
}

fn insert_plugin_schemas(schemas: &mut BTreeMap<String, Value>) {
    insert_schema::<AttachmentConvertParams>(schemas, "AttachmentConvertParams");
    insert_schema::<AttachmentConvertResult>(schemas, "AttachmentConvertResult");
    insert_schema::<AuthAccountParams>(schemas, "AuthAccountParams");
    insert_schema::<AuthChallengeParams>(schemas, "AuthChallengeParams");
    insert_schema::<AuthLoginParams>(schemas, "AuthLoginParams");
    insert_schema::<AuthLoginResult>(schemas, "AuthLoginResult");
    insert_schema::<AuthLogoutResult>(schemas, "AuthLogoutResult");
    insert_schema::<AuthResolveParams>(schemas, "AuthResolveParams");
    insert_schema::<AuthResolveResult>(schemas, "AuthResolveResult");
    insert_schema::<AuthStatusResult>(schemas, "AuthStatusResult");
    insert_schema::<CancelRequestParams>(schemas, "CancelRequestParams");
    insert_schema::<CommandInvokeParams>(schemas, "CommandInvokeParams");
    insert_schema::<CommandListResult>(schemas, "CommandListResult");
    insert_schema::<CompactionRpcParams>(schemas, "CompactionRpcParams");
    insert_schema::<CompactionRpcResult>(schemas, "CompactionRpcResult");
    insert_schema::<EnqueueDelivery>(schemas, "EnqueueDelivery");
    insert_schema::<FileChangeSnapshot>(schemas, "FileChangeSnapshot");
    insert_schema::<HookErrorPolicy>(schemas, "HookErrorPolicy");
    insert_schema::<HookEvent>(schemas, "HookEvent");
    insert_schema::<HookInput>(schemas, "HookInput");
    insert_schema::<HookSpecificOutput>(schemas, "HookSpecificOutput");
    insert_schema::<HookUsage>(schemas, "HookUsage");
    insert_schema::<HostActionInfo>(schemas, "HostActionInfo");
    insert_schema::<HostAskPermissionParams>(schemas, "HostAskPermissionParams");
    insert_schema::<HostAskPermissionResult>(schemas, "HostAskPermissionResult");
    insert_schema::<HostCapabilities>(schemas, "HostCapabilities");
    insert_schema::<HostCommandInfo>(schemas, "HostCommandInfo");
    insert_schema::<HostCompleteParams>(schemas, "HostCompleteParams");
    insert_schema::<HostCompleteResult>(schemas, "HostCompleteResult");
    insert_schema::<HostEmitHintResult>(schemas, "HostEmitHintResult");
    insert_schema::<HostEnqueuePromptParams>(schemas, "HostEnqueuePromptParams");
    insert_schema::<HostEnqueuePromptResult>(schemas, "HostEnqueuePromptResult");
    insert_schema::<HostInvokeToolParams>(schemas, "HostInvokeToolParams");
    insert_schema::<HostInvokeToolResult>(schemas, "HostInvokeToolResult");
    insert_schema::<HostListCommandsParams>(schemas, "HostListCommandsParams");
    insert_schema::<HostListCommandsResult>(schemas, "HostListCommandsResult");
    insert_schema::<HostListPeersParams>(schemas, "HostListPeersParams");
    insert_schema::<HostListPeersResult>(schemas, "HostListPeersResult");
    insert_schema::<HostLogLevel>(schemas, "HostLogLevel");
    insert_schema::<HostLogParams>(schemas, "HostLogParams");
    insert_schema::<HostNoticeParams>(schemas, "HostNoticeParams");
    insert_schema::<HostSelectItem>(schemas, "HostSelectItem");
    insert_schema::<HostSelectParams>(schemas, "HostSelectParams");
    insert_schema::<HostSelectResult>(schemas, "HostSelectResult");
    insert_schema::<HostSendMessageParams>(schemas, "HostSendMessageParams");
    insert_schema::<HostSendMessageResult>(schemas, "HostSendMessageResult");
    insert_schema::<HostStandingStateParams>(schemas, "HostStandingStateParams");
    insert_schema::<InitializeParams>(schemas, "InitializeParams");
    insert_schema::<InputModality>(schemas, "InputModality");
    insert_schema::<PeerSessionInfo>(schemas, "PeerSessionInfo");
    insert_schema::<PermissionDecision>(schemas, "PermissionDecision");
    insert_schema::<PermissionHookStage>(schemas, "PermissionHookStage");
    insert_schema::<PluginCapabilities>(schemas, "PluginCapabilities");
    insert_schema::<PluginCommand>(schemas, "PluginCommand");
    insert_schema::<PluginCommandArg>(schemas, "PluginCommandArg");
    insert_schema::<PluginCommandContext>(schemas, "PluginCommandContext");
    insert_schema::<PluginCommandOutput>(schemas, "PluginCommandOutput");
    insert_schema::<PluginCommandOutputMode>(schemas, "PluginCommandOutputMode");
    insert_schema::<PluginConfig>(schemas, "PluginConfig");
    insert_schema::<PluginDiagnostic>(schemas, "PluginDiagnostic");
    insert_schema::<PluginDiagnosticStatus>(schemas, "PluginDiagnosticStatus");
    insert_schema::<PluginHint>(schemas, "PluginHint");
    insert_schema::<PluginHookResult>(schemas, "PluginHookResult");
    insert_schema::<PluginHookSubscription>(schemas, "PluginHookSubscription");
    insert_schema::<PluginManifest>(schemas, "PluginManifest");
    insert_schema::<PluginNoticeSeverity>(schemas, "PluginNoticeSeverity");
    insert_schema::<PluginServiceState>(schemas, "PluginServiceState");
    insert_schema::<PluginServiceStatus>(schemas, "PluginServiceStatus");
    insert_schema::<PromptSection>(schemas, "PromptSection");
    insert_schema::<PromptSectionsParams>(schemas, "PromptSectionsParams");
    insert_schema::<PromptSectionsResult>(schemas, "PromptSectionsResult");
    insert_schema::<PromptSuggestParams>(schemas, "PromptSuggestParams");
    insert_schema::<PromptSuggestResult>(schemas, "PromptSuggestResult");
    insert_schema::<PromptWaitKind>(schemas, "PromptWaitKind");
    insert_schema::<ProviderWireHints>(schemas, "ProviderWireHints");
    insert_schema::<ReasoningEffort>(schemas, "ReasoningEffort");
    insert_schema::<ServiceRestartParams>(schemas, "ServiceRestartParams");
    insert_schema::<ServiceRestartResult>(schemas, "ServiceRestartResult");
    insert_schema::<SessionContextSnapshot>(schemas, "SessionContextSnapshot");
    insert_schema::<SessionMode>(schemas, "SessionMode");
    insert_schema::<StatsSummaryParams>(schemas, "StatsSummaryParams");
    insert_schema::<StatsSummaryResult>(schemas, "StatsSummaryResult");
    insert_schema::<StatsWindow>(schemas, "StatsWindow");
    insert_schema::<TaskCancelParams>(schemas, "TaskCancelParams");
    insert_schema::<TaskCancelResult>(schemas, "TaskCancelResult");
    insert_schema::<TaskDetachParams>(schemas, "TaskDetachParams");
    insert_schema::<TaskDetachResult>(schemas, "TaskDetachResult");
    insert_schema::<TaskFinalState>(schemas, "TaskFinalState");
    insert_schema::<TaskFinishedParams>(schemas, "TaskFinishedParams");
    insert_schema::<TaskOutputParams>(schemas, "TaskOutputParams");
    insert_schema::<TaskOutputStream>(schemas, "TaskOutputStream");
    insert_schema::<TaskStartedParams>(schemas, "TaskStartedParams");
    insert_schema::<ToolCallParams>(schemas, "ToolCallParams");
    insert_schema::<ToolCallResult>(schemas, "ToolCallResult");
    insert_schema::<ToolDefinition>(schemas, "ToolDefinition");
    insert_schema::<WireAttachmentSource>(schemas, "WireAttachmentSource");
    insert_schema::<WireContentBlock>(schemas, "WireContentBlock");
    insert_schema::<WireMessage>(schemas, "WireMessage");
    insert_schema::<WireRole>(schemas, "WireRole");
}

fn insert_display_and_sandbox_schemas(schemas: &mut BTreeMap<String, Value>) {
    insert_schema::<DisplayBlock>(schemas, "DisplayBlock");
    insert_schema::<DisplayField>(schemas, "DisplayField");
    insert_schema::<ToolDisplay>(schemas, "ToolDisplay");

    insert_schema::<LinuxSandboxBackend>(schemas, "LinuxSandboxBackend");
    insert_schema::<SandboxSpec>(schemas, "SandboxSpec");
}

fn insert_tui_schemas(schemas: &mut BTreeMap<String, Value>) {
    insert_schema::<AnsiPalette>(schemas, "AnsiPalette");
    insert_schema::<ContextInput>(schemas, "ContextInput");
    insert_schema::<GlyphsInput>(schemas, "GlyphsInput");
    insert_schema::<HitRegionAction>(schemas, "HitRegionAction");
    insert_schema::<ModelInput>(schemas, "ModelInput");
    insert_schema::<PluginThemeInput>(schemas, "PluginThemeInput");
    insert_schema::<PluginViewPayload>(schemas, "PluginViewPayload");
    insert_schema::<RenderContextInput>(schemas, "RenderContextInput");
    insert_schema::<StatusLineInput>(schemas, "StatusLineInput");
    insert_schema::<StatusLineOutput>(schemas, "StatusLineOutput");
    insert_schema::<SurfaceHitRegion>(schemas, "SurfaceHitRegion");
    insert_schema::<ThemeInput>(schemas, "ThemeInput");
    insert_schema::<ThemeStyle>(schemas, "ThemeStyle");
    insert_schema::<TranscriptViewHintsInput>(schemas, "TranscriptViewHintsInput");
    insert_schema::<TranscriptViewMode>(schemas, "TranscriptViewMode");
    insert_schema::<ViewFilter>(schemas, "ViewFilter");
    insert_schema::<ViewTab>(schemas, "ViewTab");
}

fn insert_schema<T: JsonSchema>(map: &mut BTreeMap<String, Value>, name: &str) {
    let schema = schemars::schema_for!(T);
    let value = serde_json::to_value(schema).expect("serialize JSON schema");
    _ = map.insert(name.to_owned(), value);
}

fn assert_tolerates_unknown<T: DeserializeOwned>(name: &str, mut value: Value) {
    let obj = value
        .as_object_mut()
        .expect("test fixture must be a JSON object");
    _ = obj.insert(
        "_future_unknown_field".into(),
        json!({ "nested": [1, "two", true] }),
    );
    let result = serde_json::from_value::<T>(value);
    let err = result.err();
    assert!(
        err.is_none(),
        "DTO `{name}` rejected unknown field: {err:?}"
    );
}
