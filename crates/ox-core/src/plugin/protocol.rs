//! Plugin protocol constants, DTOs, host request parser, and error types.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use ox_jsonrpc::RpcError;
pub use ox_jsonrpc::{CANCEL_REQUEST_METHOD, CancelRequestParams, REQUEST_CANCELLED};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use super::view::{
    BarItem, ColumnAlign, HeatmapDay, KpiItem, MAX_HEATMAP_LEVEL, MAX_VIEW_BAR_ITEMS,
    MAX_VIEW_BLOCKS, MAX_VIEW_FILTERS, MAX_VIEW_HEATMAP_DAYS, MAX_VIEW_KPI_ITEMS,
    MAX_VIEW_LABEL_CHARS, MAX_VIEW_METER_SEGMENTS, MAX_VIEW_NOTICE_CHARS, MAX_VIEW_TABLE_COLUMNS,
    MAX_VIEW_TABLE_ROWS, MAX_VIEW_TABS, MeterSegment, MeterStatus, MeterTone, NoticeTone,
    PluginView, TableColumn, ViewBlock, ViewFilter, ViewTab,
};
use crate::catalog::InputModality;
use crate::hooks::{
    HookErrorPolicy, HookEvent, HookSpecificOutput, PermissionDecision, matches_tool_matcher,
};
use crate::message::{Message, ToolSpec};
use crate::prompt::PromptSection;
pub use crate::tools::display::{DisplayBlock, DisplayField, ToolDisplay};

/// Plugin protocol version negotiated during `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable injected into plugin subprocesses with the active SQLite state DB path.
pub const OX_STATE_DB_ENV: &str = "OX_STATE_DB";

/// Default RPC request timeout for a plugin process (30 seconds).
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 30_000;

/// Standardized host callback method for structured plugin log messages.
pub const HOST_METHOD_LOG: &str = "host/log";

/// Standardized host callback method for requesting a tool permission decision.
pub const HOST_METHOD_ASK_PERMISSION: &str = "host/ask_permission";

/// Standardized host callback method for invoking a registered host tool.
pub const HOST_METHOD_INVOKE_TOOL: &str = "host/invoke_tool";

/// Standardized host callback method for running a model completion through the host.
pub const HOST_METHOD_COMPLETE: &str = "host/complete";

/// Standardized host callback method for emitting a dynamic contextual TUI hint.
pub const HOST_METHOD_EMIT_HINT: &str = "host/emit_hint";

/// Tool declaration advertised by a plugin manifest.
pub type ToolDefinition = ToolSpec;

/// Configuration for a single long-lived stdio JSON-RPC plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Human-readable plugin name.
    pub name: String,
    /// Executable and arguments used to launch the plugin process.
    #[serde(default)]
    pub command: Vec<String>,
    /// Whether this plugin is enabled (defaults to `true` when omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Optional per-request timeout in milliseconds (defaults to [`DEFAULT_PLUGIN_TIMEOUT_MS`],
    /// or `0` to disable per-RPC timeouts while keeping `initialize` and `shutdown` bounded).
    pub timeout_ms: Option<u64>,
    /// Additional environment variables passed to the plugin process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional plugin-specific configuration forwarded verbatim in `initialize`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
}

impl PluginConfig {
    /// Returns whether this plugin is enabled (defaults to `true` when [`Self::enabled`] is
    /// `None`).
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Returns the effective per-RPC timeout duration for this plugin, or `None` when
    /// [`Self::timeout_ms`] is `Some(0)` (unbounded per-RPC timeout).
    #[must_use]
    pub fn timeout(&self) -> Option<Duration> {
        match self.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms)),
            None => Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)),
        }
    }
}

/// Argument declaration for a plugin-provided slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandArg {
    /// Argument name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the argument must be supplied when invoking the command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

/// Slash command advertised by a plugin in its [`PluginManifest`] or via `command/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommand {
    /// Command name (without leading slash).
    pub name: String,
    /// Short description shown in command palettes or help output.
    pub description: String,
    /// Optional default keybinding hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_keybinding: Option<String>,
    /// Optional argument declarations accepted by `command/invoke`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PluginCommandArg>,
}

/// How the host should present or handle output returned by `command/invoke`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCommandOutputMode {
    /// Render the output as a Markdown message in the transcript.
    #[default]
    Markdown,
    /// Render the output as a plain system notice in the transcript.
    System,
    /// Submit the output as a user prompt to the agent.
    Prompt,
}

/// Snapshot of the active session's context window utilization and message breakdown.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextSnapshot {
    /// Active wire model identifier.
    pub model: String,
    /// Active provider name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Active session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Configured model context window size in tokens, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Latest provider-reported context fill in tokens.
    #[serde(default)]
    pub latest_context_tokens: u64,
    /// Configured auto-compaction threshold percentage (`0..=100`), when auto-compaction is
    /// enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_pct: Option<u8>,
    /// Estimated tokens occupied by the active system prompt.
    #[serde(default)]
    pub system_tokens: u64,
    /// Estimated tokens occupied by active tool JSON schemas.
    #[serde(default)]
    pub tool_schema_tokens: u64,
    /// Estimated tokens occupied by a leading compaction summary message.
    #[serde(default)]
    pub compaction_summary_tokens: u64,
    /// Estimated tokens occupied by user text turns.
    #[serde(default)]
    pub user_tokens: u64,
    /// Estimated tokens occupied by assistant text and tool call arguments.
    #[serde(default)]
    pub assistant_tokens: u64,
    /// Estimated tokens occupied by tool result outputs.
    #[serde(default)]
    pub tool_output_tokens: u64,
    /// Estimated tokens occupied by reasoning and redacted reasoning blocks.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Estimated tokens occupied by multimodal attachments.
    #[serde(default)]
    pub attachment_tokens: u64,
    /// Number of human user turns in the active conversation history.
    #[serde(default)]
    pub user_turns: u64,
    /// Number of assistant messages in the active conversation history.
    #[serde(default)]
    pub assistant_messages: u64,
    /// Number of registered tools exposed to the model.
    #[serde(default)]
    pub tool_count: u64,
    /// Number of deferred tool schemas currently loaded in the session.
    #[serde(default)]
    pub deferred_tools_loaded: u64,
    /// Number of tool result blocks in the active conversation history.
    #[serde(default)]
    pub tool_result_count: u64,
    /// Tool name and estimated token size of the largest tool result in the session, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub largest_tool_output: Option<(String, u64)>,
}

/// Runtime context passed to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandContext {
    /// Path to the host's SQLite state database, when backed by a file on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_db_path: Option<PathBuf>,
    /// Active session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Active workspace directory, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Active wire model identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Active provider name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional snapshot of the active session's context window breakdown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_context: Option<SessionContextSnapshot>,
}

/// Rendered output returned by a plugin in response to `command/invoke`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginCommandOutput {
    /// Rendered prompt or text returned by the command.
    pub content: String,
    /// Optional short description of the rendered command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Presentation or dispatch mode for [`Self::content`] (defaults to `markdown`).
    #[serde(default)]
    pub mode: PluginCommandOutputMode,
    /// Optional declarative read-only view rendered by UI hosts when supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<PluginView>,
}

/// Lifecycle hook subscription advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHookSubscription {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional tool name filter (exact name or `*` glob, such as `mcp__*`) for tool events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Error handling policy for blocking-capable events (defaults to [`HookErrorPolicy::Allow`]).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
}

impl PluginHookSubscription {
    /// Returns `true` when this subscription applies to `event` and optional `tool_name`.
    pub fn matches(&self, event: HookEvent, tool_name: Option<&str>) -> bool {
        self.event == event && matches_tool_matcher(self.matcher.as_deref(), tool_name)
    }
}

/// Result returned by a plugin in response to `hook/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHookResult {
    /// When `true`, blocks the operation with [`Self::reason`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub block: bool,
    /// Optional human-readable reason when [`Self::block`] is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional system message injected when the hook allows the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
    /// Optional structured hook output for input mutation, context, or permission decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,
}

/// Parameters sent to a plugin when querying dynamic system prompt sections via `prompt/sections`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSectionsParams {
    /// Optional working directory for the current session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Parameters sent to a plugin when converting an attachment via `attachment/convert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentConvertParams {
    /// MIME media type of the input attachment (for example `application/pdf`).
    pub media_type: String,
    /// Optional original filename.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Optional path to a local file on disk (preferred for large files such as videos or PDFs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Optional standard base64-encoded payload for in-memory or inline attachments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Input modalities accepted by the target model so the plugin can tailor its output blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_modalities: Vec<InputModality>,
}

/// Contextual TUI hint advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHint {
    /// Stable identifier used for rate limiting and dismissal persistence.
    pub id: String,
    /// Single-line tip text rendered in the TUI hint bar.
    pub text: String,
    /// Optional selection priority (higher values win, defaults to `0`).
    #[serde(default)]
    pub priority: i32,
}

/// Parameters sent to a compaction plugin via `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRpcParams {
    /// Older conversation messages selected for summarization.
    pub messages: Vec<Message>,
    /// Prior compaction summary when performing an incremental compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<String>,
    /// Optional user-supplied focus instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    /// Optional guidance injected by `PreCompact` hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_guidance: Option<String>,
    /// Compaction trigger (`"manual"` or `"auto"`).
    pub trigger: String,
    /// Active wire model identifier.
    pub model: String,
    /// Active workspace directory used for prompt resolution and `{{cwd}}` rendering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Optional custom compaction prompt file path from `[compaction].prompt_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_file: Option<PathBuf>,
    /// Optional inline compaction prompt override from `[compaction].prompt`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_override: Option<String>,
    /// Pre-formatted `<active-skills>` block for on-demand skills active in the compacted prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_skills: Option<String>,
}

/// Result returned by a compaction plugin in response to `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRpcResult {
    /// Summarized conversation body replacing the compacted prefix.
    pub summary: String,
}

/// Capabilities and metadata returned by a plugin in response to `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Plugin identifier.
    pub name: String,
    /// Semantic version string reported by the plugin.
    pub version: String,
    /// Tools provided by the plugin.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Commands provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
    /// Lifecycle hooks subscribed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<PluginHookSubscription>,
    /// Static system prompt sections contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_sections: Vec<PromptSection>,
    /// Media types or wildcard patterns (for example `application/pdf`, `video/*`) supported by
    /// this plugin's `attachment/convert` RPC.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_converters: Vec<String>,
    /// Static contextual hints contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<PluginHint>,
    /// Whether this plugin handles custom conversation compaction via `compaction/compact`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compaction: bool,
}

/// Log severity for standardized `host/log` callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostLogLevel {
    /// Very fine-grained diagnostic trace output.
    Trace,
    /// Diagnostic debug output.
    Debug,
    /// Informational message.
    Info,
    /// Recoverable warning.
    Warn,
    /// Error condition.
    Error,
}

/// Parameters for the standardized `host/log` callback request or notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLogParams {
    /// Severity level of the log entry.
    pub level: HostLogLevel,
    /// Human-readable log message.
    pub message: String,
    /// Optional subsystem or module target name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Parameters for the standardized `host/ask_permission` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAskPermissionParams {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// Tool arguments being evaluated.
    pub arguments: Value,
    /// Optional human-readable reason for the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result returned by the host for a `host/ask_permission` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAskPermissionResult {
    /// Permission decision rendered by the host.
    pub decision: PermissionDecision,
    /// Optional human-readable explanation for the decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parameters for the standardized `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInvokeToolParams {
    /// Name of the registered host tool to invoke.
    pub name: String,
    /// JSON arguments passed to the tool.
    pub arguments: Value,
}

/// Result returned by the host for a `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInvokeToolResult {
    /// Text output returned by the tool.
    pub content: String,
    /// Whether the tool reported an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// Parameters for the standardized `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompleteParams {
    /// User prompt sent to the model.
    pub prompt: String,
    /// Optional system prompt override for the completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Optional maximum output token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// Result returned by the host for a `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompleteResult {
    /// Text generated by the model.
    pub content: String,
}

/// Parsed standardized plugin-to-host callback request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRequest {
    /// Structured log message (`host/log`).
    Log(HostLogParams),
    /// Tool permission check (`host/ask_permission`).
    AskPermission(HostAskPermissionParams),
    /// Host tool invocation (`host/invoke_tool`).
    InvokeTool(HostInvokeToolParams),
    /// Host model completion (`host/complete`).
    Complete(HostCompleteParams),
    /// Dynamic contextual TUI hint (`host/emit_hint`).
    EmitHint(PluginHint),
}

impl HostRequest {
    /// Parses a standardized `host/*` callback method and JSON params.
    ///
    /// Returns `Ok(None)` for methods outside the standardized `host/*` set, or `Err(RpcError)`
    /// with [`super::RPC_INVALID_PARAMS`] when a known method receives invalid params.
    pub fn parse(method: &str, params: Value) -> Result<Option<Self>, RpcError> {
        fn parse_params<T: serde::de::DeserializeOwned>(
            method: &str,
            params: Value,
        ) -> Result<T, RpcError> {
            serde_json::from_value(params).map_err(|err| {
                RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
            })
        }

        match method {
            HOST_METHOD_LOG => parse_params(method, params).map(|parsed| Some(Self::Log(parsed))),

            HOST_METHOD_ASK_PERMISSION => {
                parse_params(method, params).map(|parsed| Some(Self::AskPermission(parsed)))
            }

            HOST_METHOD_INVOKE_TOOL => {
                parse_params(method, params).map(|parsed| Some(Self::InvokeTool(parsed)))
            }

            HOST_METHOD_COMPLETE => {
                parse_params(method, params).map(|parsed| Some(Self::Complete(parsed)))
            }

            HOST_METHOD_EMIT_HINT => {
                parse_params(method, params).map(|parsed| Some(Self::EmitHint(parsed)))
            }

            _ => Ok(None),
        }
    }
}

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
                { "event": "PreToolUse", "matcher": "mcp__*", "on_error": "block" },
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
                sub.matches(event, tool_name),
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
                json!({ "prompt": "summarize", "system": "be brief", "max_tokens": 64 }),
                HostRequest::Complete(HostCompleteParams {
                    prompt: "summarize".into(),
                    system: Some("be brief".into()),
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
            state_db_path: None,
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
            }),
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
            view: Some(PluginView {
                title: "Stats".into(),
                filters: Vec::new(),
                active_filter: None,
                tabs: vec![ViewTab {
                    id: "overview".into(),
                    label: "Overview".into(),
                    scope_label: None,
                    filterable: false,
                    blocks: vec![ViewBlock::Notice {
                        tone: NoticeTone::Info,
                        text: "No data yet.".into(),
                    }],
                }],
            }),
        };
        let encoded_out = serde_json::to_value(&with_view).unwrap();
        let decoded_out: PluginCommandOutput = serde_json::from_value(encoded_out).unwrap();
        assert_eq!(decoded_out, with_view);
    }
}
