//! Plugin protocol re-exports from [`ox_protocol::plugin`] and host-side [`PluginError`].

pub use ox_protocol::plugin::{
    AttachmentConvertParams, AttachmentConvertResult, CANCEL_REQUEST_METHOD, CancelRequestParams,
    CommandInvokeParams, CommandListResult, CompactionRpcResult, DEFAULT_PLUGIN_TIMEOUT_MS,
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
    HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE,
    HostAskPermissionParams, HostAskPermissionResult, HostCapabilities, HostCompleteParams,
    HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult, HostListPeersParams,
    HostListPeersResult, HostLogLevel, HostLogParams, HostRequest, HostSendMessageParams,
    HostSendMessageResult, InitializeParams, METHOD_SERVICE_RESTART, METHOD_TASK_CANCEL,
    METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, NegotiatedProtocol,
    PROTOCOL_VERSION, PeerSessionInfo, PluginCapabilities, PluginCommand, PluginCommandArg,
    PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode, PluginConfig, PluginHint,
    PluginHookResult, PluginHookSubscription, PluginManifest, PromptSectionsParams,
    PromptSectionsResult, ProtocolVersionMismatch, REQUEST_CANCELLED, ReasoningEffort,
    SUPPORTED_PROTOCOL_VERSIONS, ServiceRestartParams, ServiceRestartResult,
    SessionContextSnapshot, TaskCancelParams, TaskCancelResult, TaskFinalState, TaskFinishedParams,
    TaskOutputParams, TaskOutputStream, TaskStartedParams, ToolCallParams, ToolCallResult,
    ToolDefinition, negotiate_protocol,
};
use thiserror::Error;

use crate::message::Message;

/// Parameters sent to a compaction plugin via `compaction/compact`.
pub type CompactionRpcParams = ox_protocol::plugin::CompactionRpcParams<Message>;

/// Errors produced while spawning or communicating with a plugin process.
#[derive(Debug, Error)]
pub enum PluginError {
    /// `PluginConfig::command` was empty.
    #[error("plugin command must contain at least an executable name")]
    EmptyCommand,
    /// Failed to spawn the plugin subprocess.
    #[error("failed to spawn plugin `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// I/O error on plugin stdin or stdout.
    #[error("plugin I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization error.
    #[error("plugin JSON error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Malformed or unexpected JSON-RPC message.
    #[error("plugin protocol error: {0}")]
    Protocol(String),
    /// Host and plugin could not agree on a shared protocol version.
    #[error("{0}")]
    IncompatibleProtocol(#[from] ProtocolVersionMismatch),
    /// JSON-RPC error response returned by the plugin.
    #[error("plugin RPC error ({code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// Plugin did not respond before the configured timeout elapsed.
    #[error("plugin request timed out after {0} ms")]
    Timeout(u64),
    /// Request was cancelled by the caller before the plugin responded.
    #[error("plugin request cancelled")]
    Cancelled,
    /// Plugin closed stdout before replying to an in-flight request.
    #[error("plugin process closed connection unexpectedly")]
    Closed,
    /// Plugin remained unavailable after repeated restart attempts.
    #[error(
        "plugin `{plugin}` is unavailable after {attempts} failed restart {} (run `/plugin reload` to retry): {last_error}",
        if *attempts == 1 { "attempt" } else { "attempts" }
    )]
    Unavailable {
        /// Plugin name.
        plugin: String,
        /// Number of consecutive failed restart attempts.
        attempts: usize,
        /// Error message from the most recent restart attempt.
        last_error: String,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::hooks::{HookErrorPolicy, HookEvent};
    use crate::plugin::RPC_INVALID_PARAMS;
    use crate::test_support::{TEST_MODEL, TEST_PROVIDER};

    #[test]
    fn plugin_config_timeout_uses_default_and_override() {
        let default_cfg = PluginConfig {
            name: "default".into(),
            command: vec!["sh".into()],
            enabled: None,
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert!(default_cfg.is_enabled());
        assert_eq!(
            default_cfg.timeout(),
            Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS))
        );

        let custom_cfg = PluginConfig {
            name: "custom".into(),
            command: vec!["sh".into()],
            enabled: Some(false),
            timeout_ms: Some(250),
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert!(!custom_cfg.is_enabled());
        assert_eq!(custom_cfg.timeout(), Some(Duration::from_millis(250)));

        let unbounded_cfg = PluginConfig {
            name: "unbounded".into(),
            command: vec!["sh".into()],
            enabled: None,
            timeout_ms: Some(0),
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert!(unbounded_cfg.is_enabled());
        assert_eq!(unbounded_cfg.timeout(), None);
    }

    #[test]
    fn manifest_hooks_default_and_subscription_matcher() {
        let minimal: PluginManifest =
            serde_json::from_value(json!({ "name": "minimal", "version": "0.1.0" })).unwrap();
        assert_eq!(minimal.hooks, Vec::new());
        assert_eq!(minimal.prompt_sections, Vec::new());
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json.get("hooks").is_none());
        assert!(minimal_json.get("prompt_sections").is_none());

        let with_hooks: PluginManifest = serde_json::from_value(json!({
            "name": "guard",
            "version": "0.1.0",
            "commands": [
                {
                    "name": "hello",
                    "description": "Say hello",
                    "default_keybinding": "ctrl+h",
                },
            ],
            "hooks": [
                { "event": "PreToolUse", "matchers": ["mcp__*"], "on_error": "block" },
                { "event": "Stop" },
            ],
        }))
        .unwrap();
        assert_eq!(with_hooks.commands.len(), 1);
        assert_eq!(
            with_hooks.commands[0].default_keybinding.as_deref(),
            Some("ctrl+h")
        );
        assert_eq!(with_hooks.hooks.len(), 2);
        assert_eq!(with_hooks.hooks[0].on_error, HookErrorPolicy::Block);
        assert_eq!(with_hooks.hooks[1].on_error, HookErrorPolicy::Allow);

        let sub = &with_hooks.hooks[0];
        let cases = [
            (HookEvent::PreToolUse, Some("mcp__github__list"), true),
            (HookEvent::PreToolUse, Some("bash"), false),
            (HookEvent::PreToolUse, None, false),
            (HookEvent::PostToolUse, Some("mcp__github__list"), false),
        ];
        for (event, tool_name, expected) in cases {
            assert_eq!(
                crate::hooks::subscription_matches(sub, event, tool_name),
                expected,
                "event={event:?} tool_name={tool_name:?}"
            );
        }
    }

    #[test]
    fn host_request_parse_handles_all_methods_unknown_and_invalid_params() {
        let valid_cases = [
            (
                HOST_METHOD_LOG,
                json!({ "level": "warn", "message": "disk low", "target": "storage" }),
                HostRequest::Log(HostLogParams {
                    level: HostLogLevel::Warn,
                    message: "disk low".into(),
                    target: Some("storage".into()),
                }),
            ),
            (
                HOST_METHOD_ASK_PERMISSION,
                json!({ "tool_name": "bash", "arguments": { "cmd": "ls" }, "reason": "inspect" }),
                HostRequest::AskPermission(HostAskPermissionParams {
                    tool_name: "bash".into(),
                    arguments: json!({ "cmd": "ls" }),
                    reason: Some("inspect".into()),
                }),
            ),
            (
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "read", "arguments": { "path": "README.md" } }),
                HostRequest::InvokeTool(HostInvokeToolParams {
                    name: "read".into(),
                    arguments: json!({ "path": "README.md" }),
                }),
            ),
            (
                HOST_METHOD_COMPLETE,
                json!({
                    "prompt": "summarize",
                    "system": "be brief",
                    "profile": "fast",
                    "reasoning_effort": "low",
                    "max_tokens": 64,
                }),
                HostRequest::Complete(HostCompleteParams {
                    prompt: "summarize".into(),
                    system: Some("be brief".into()),
                    profile: Some("fast".into()),
                    model: None,
                    reasoning_effort: Some(ReasoningEffort::Low),
                    max_tokens: Some(64),
                }),
            ),
        ];
        for (method, params, expected) in valid_cases {
            assert_eq!(
                HostRequest::parse(method, params).unwrap(),
                Some(expected),
                "method `{method}`"
            );
        }

        assert_eq!(
            HostRequest::parse("ui/confirm", json!({ "prompt": "ok?" })).unwrap(),
            None
        );

        for method in [
            HOST_METHOD_LOG,
            HOST_METHOD_ASK_PERMISSION,
            HOST_METHOD_INVOKE_TOOL,
            HOST_METHOD_COMPLETE,
        ] {
            let err = HostRequest::parse(method, json!({})).unwrap_err();
            assert_eq!(err.code, RPC_INVALID_PARAMS, "method `{method}`");
            assert!(err.message.contains(method), "method `{method}`");
        }
    }

    #[test]
    fn plugin_hints_and_emit_hint_params_round_trip() {
        let mut manifest: PluginManifest =
            serde_json::from_value(json!({ "name": "hint-plugin", "version": "0.1.0" })).unwrap();
        let empty_json = serde_json::to_value(&manifest).unwrap();
        assert!(empty_json.get("hints").is_none());

        manifest.hints.push(PluginHint {
            id: "hint.demo".into(),
            text: "Use /demo to run the demo".into(),
            priority: 15,
        });
        let encoded = serde_json::to_string(&manifest).unwrap();
        let decoded: PluginManifest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.hints, manifest.hints);

        let params: PluginHint = serde_json::from_value(json!({
            "id": "hint.dynamic",
            "text": "Dynamic plugin tip",
        }))
        .unwrap();
        assert_eq!(params.id, "hint.dynamic");
        assert_eq!(params.text, "Dynamic plugin tip");
        assert_eq!(params.priority, 0);

        let parsed = HostRequest::parse(
            HOST_METHOD_EMIT_HINT,
            json!({
                "id": "hint.dynamic",
                "text": "Dynamic plugin tip",
                "priority": 42,
            }),
        )
        .unwrap();
        assert_eq!(
            parsed,
            Some(HostRequest::EmitHint(PluginHint {
                id: "hint.dynamic".into(),
                text: "Dynamic plugin tip".into(),
                priority: 42,
            }))
        );
    }

    #[test]
    fn command_context_and_output_round_trip_with_session_context_and_view() {
        let minimal_ctx: PluginCommandContext = serde_json::from_value(json!({})).unwrap();
        assert_eq!(minimal_ctx.session_context, None);

        let ctx = PluginCommandContext {
            session_id: Some("session-1".into()),
            cwd: None,
            model: Some(TEST_MODEL.into()),
            provider: Some(TEST_PROVIDER.into()),
            session_context: Some(SessionContextSnapshot {
                model: TEST_MODEL.into(),
                provider: Some(TEST_PROVIDER.into()),
                session_id: Some("session-1".into()),
                context_window: Some(200_000),
                latest_context_tokens: 42_000,
                auto_compact_threshold_pct: Some(85),
                system_tokens: 1_200,
                tool_schema_tokens: 2_400,
                compaction_summary_tokens: 0,
                user_tokens: 800,
                assistant_tokens: 1_500,
                tool_output_tokens: 3_000,
                reasoning_tokens: 500,
                attachment_tokens: 256,
                user_turns: 3,
                assistant_messages: 4,
                tool_count: 10,
                deferred_tools_loaded: 2,
                tool_result_count: 5,
                largest_tool_output: Some(("bash".into(), 1_400)),
                ..SessionContextSnapshot::default()
            }),
            render: Some(json!({ "width": 100, "height": 24 })),
        };
        let encoded_ctx = serde_json::to_value(&ctx).unwrap();
        let decoded_ctx: PluginCommandContext = serde_json::from_value(encoded_ctx).unwrap();
        assert_eq!(decoded_ctx, ctx);

        let minimal_out: PluginCommandOutput =
            serde_json::from_value(json!({ "content": "plain" })).unwrap();
        assert_eq!(minimal_out.view, None);
        assert!(
            serde_json::to_value(&minimal_out)
                .unwrap()
                .get("view")
                .is_none()
        );

        let with_view = PluginCommandOutput {
            content: "fallback".into(),
            description: Some("stats".into()),
            mode: PluginCommandOutputMode::Markdown,
            view: Some(json!({
                "title": "Stats",
                "tabs": [{
                    "id": "overview",
                    "label": "Overview",
                    "lines": ["No data yet."],
                }],
            })),
        };
        let encoded_out = serde_json::to_value(&with_view).unwrap();
        let decoded_out: PluginCommandOutput = serde_json::from_value(encoded_out).unwrap();
        assert_eq!(decoded_out, with_view);
    }

    #[test]
    fn prompt_sections_params_round_trip_with_and_without_trusted() {
        let empty = PromptSectionsParams::default();
        let empty_json = serde_json::to_value(&empty).unwrap();
        assert_eq!(empty_json, json!({}));
        assert_eq!(
            serde_json::from_value::<PromptSectionsParams>(empty_json).unwrap(),
            empty
        );

        let omitted_trusted: PromptSectionsParams =
            serde_json::from_value(json!({ "cwd": "/workspace" })).unwrap();
        assert_eq!(
            omitted_trusted,
            PromptSectionsParams {
                cwd: Some("/workspace".into()),
                trusted: None,
            }
        );
        assert!(
            serde_json::to_value(&omitted_trusted)
                .unwrap()
                .get("trusted")
                .is_none()
        );

        for trusted in [true, false] {
            let params = PromptSectionsParams {
                cwd: Some("/workspace".into()),
                trusted: Some(trusted),
            };
            let encoded = serde_json::to_value(&params).unwrap();
            assert_eq!(
                encoded,
                json!({
                    "cwd": "/workspace",
                    "trusted": trusted,
                })
            );
            let decoded: PromptSectionsParams = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, params);
        }
    }
}
