//! Standardized plugin-to-host callback methods, wire DTOs, and parser.

use std::path::PathBuf;

use ox_jsonrpc::{RpcError, parse_optional_params, parse_params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{PermissionDecision, PluginHint, ReasoningEffort};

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

/// Standardized host callback method for delivering a peer message through the active mailbox.
pub const HOST_METHOD_SEND_MESSAGE: &str = "host/send_message";

/// Standardized host callback method for listing registered peers in the active mailbox.
pub const HOST_METHOD_LIST_PEERS: &str = "host/list_peers";

/// Standardized host callback notification for reporting active standing hook count.
pub const HOST_METHOD_STANDING_STATE: &str = "host/standing_state";

/// Standardized host callback notification for updating or clearing a plugin status notice.
pub const HOST_METHOD_NOTICE: &str = "host/notice";

/// Standardized host callback request for enqueuing a prompt into a live session.
pub const HOST_METHOD_ENQUEUE_PROMPT: &str = "host/enqueue_prompt";

/// Standardized host callback request for presenting an interactive single-choice picker.
pub const HOST_METHOD_SELECT: &str = "host/select";

/// Standardized host callback request for querying the live command and keymap action catalog.
pub const HOST_METHOD_LIST_COMMANDS: &str = "host/list_commands";

/// All standardized `host/*` callback method names supported by protocol v1.
pub(super) const ALL_HOST_METHODS: &[&str] = &[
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

/// Log severity for standardized `host/log` callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostAskPermissionParams {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// Tool arguments being evaluated.
    pub arguments: Value,
    /// Optional human-readable reason for the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by the host for a `host/ask_permission` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostAskPermissionResult {
    /// Permission decision rendered by the host.
    pub decision: PermissionDecision,
    /// Optional human-readable explanation for the decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parameters for the standardized `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostInvokeToolParams {
    /// Name of the registered host tool to invoke.
    pub name: String,
    /// JSON arguments passed to the tool.
    pub arguments: Value,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by the host for a `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostInvokeToolResult {
    /// Text output returned by the tool.
    pub content: String,
    /// Whether the tool reported an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// Parameters for the standardized `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCompleteParams {
    /// User prompt sent to the model.
    pub prompt: String,
    /// Optional system prompt override for the completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Optional named model profile resolved from `[profiles]` in host configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort level override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional host-side wall-clock timeout in milliseconds for the completion request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result returned by the host for a `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCompleteResult {
    /// Text generated by the model.
    pub content: String,
    /// Optional wire-normalized reason the model stopped generating tokens,
    /// such as `"end_turn"`, `"max_tokens"`, `"tool_use"`, or `"stop_sequence"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

/// Result returned by the host for a `host/emit_hint` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostEmitHintResult {
    /// Whether the hint was accepted for TUI evaluation.
    pub accepted: bool,
    /// Optional human-readable explanation when [`Self::accepted`] is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parameters for the standardized `host/send_message` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostSendMessageParams {
    /// Target peer identifier, or `"*"` to broadcast to all peers other than the sender.
    pub to: String,
    /// Message text payload delivered to the recipient(s).
    pub body: String,
    /// Optional sender identifier override. Defaults to the calling plugin's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by the host for a `host/send_message` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostSendMessageResult {
    /// Peer identifiers that received the message.
    pub delivered_to: Vec<String>,
}

/// Parameters for the standardized `host/list_peers` callback request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostListPeersParams {
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Live external `ox` session peer metadata returned by `host/list_peers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PeerSessionInfo {
    /// Addressable peer identifier (for example `session:<id>`).
    pub peer_id: String,
    /// Unique session identifier of the running `ox` process.
    pub session_id: String,
    /// OS process identifier of the running `ox` session.
    pub pid: u32,
    /// Working directory of the running session.
    pub cwd: PathBuf,
    /// Git repository root enclosing `cwd`, when detected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    /// Optional human-readable session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl PeerSessionInfo {
    /// Returns the basename of [`Self::repo_root`] as UTF-8, if detected.
    #[must_use]
    pub fn repo_name(&self) -> Option<&str> {
        self.repo_root
            .as_deref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
    }
}

/// Result returned by the host for a `host/list_peers` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostListPeersResult {
    /// Registered peer identifiers in deterministic sorted order.
    pub peers: Vec<String>,
    /// Live cross-process `ox` sessions discovered via the local peer registry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<PeerSessionInfo>,
}

/// Parameters for the standardized `host/standing_state` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostStandingStateParams {
    /// Number of currently active standing hooks owned by the calling plugin.
    pub active_count: usize,
}

/// Severity level for standardized `host/notice` notifications.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PluginNoticeSeverity {
    /// Neutral informational notice (default).
    #[default]
    Info,
    /// Warning notice.
    Warn,
    /// Error notice.
    Error,
    /// Highlighted accent notice.
    Accent,
}

/// Parameters for the standardized `host/notice` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostNoticeParams {
    /// Stable notice identifier used to update or clear an existing notice from the same plugin.
    pub key: String,
    /// Optional human-readable notice text. Omitting or setting `null` clears the notice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional Unix epoch millisecond timestamp when the noticed activity started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// Visual severity level (defaults to [`PluginNoticeSeverity::Info`]).
    #[serde(default)]
    pub severity: PluginNoticeSeverity,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Parameters for the standardized `host/enqueue_prompt` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostEnqueuePromptParams {
    /// Prompt text to deliver to the target session.
    pub prompt: String,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional label identifying the plugin or trigger that enqueued the prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Whether to start a new turn when the target session is idle (defaults to `true`).
    #[serde(default = "default_true")]
    pub wake_if_idle: bool,
    /// Whether to inject the prompt as mid-turn steering when a turn is already active (defaults
    /// to `true`). When `false`, the prompt is queued to start a fresh turn after the active turn
    /// finishes.
    #[serde(default = "default_true")]
    pub steer_if_busy: bool,
}

/// Delivery disposition returned by the host for a `host/enqueue_prompt` callback request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EnqueueDelivery {
    /// Target session was idle and started a new turn.
    StartedTurn,
    /// Target session was busy and queued the prompt as mid-turn steering.
    QueuedSteering,
    /// Target session was unavailable, archived, missing its working directory, or idle or stopped
    /// with `wake_if_idle: false`.
    SessionNotFound,
}

/// Result returned by the host for a `host/enqueue_prompt` callback request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostEnqueuePromptResult {
    /// Whether the prompt was accepted for delivery.
    pub accepted: bool,
    /// Delivery disposition reported by the host.
    pub delivery: EnqueueDelivery,
}

/// Selectable entry displayed by the host for a `host/select` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostSelectItem {
    /// Opaque item identifier echoed back in [`HostSelectResult::selected_id`].
    pub id: String,
    /// Primary display label shown in the picker list.
    pub label: String,
    /// Optional secondary description shown beside [`Self::label`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional keybinding or shortcut hint shown beside the entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    /// Optional logical group label (for example `"Commands"` or `"Actions"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// Parameters for the standardized `host/select` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostSelectParams {
    /// Heading displayed on the inline picker overlay.
    pub title: String,
    /// Optional filter input placeholder shown when the query is empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Selectable entries presented to the user.
    #[serde(default)]
    pub items: Vec<HostSelectItem>,
    /// Whether submitting free-text input is allowed when no item is selected (defaults to
    /// `false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_custom: bool,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by the host for a `host/select` callback request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostSelectResult {
    /// Identifier of the selected [`HostSelectItem`], if the user chose an entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_id: Option<String>,
    /// Free-text value submitted when [`HostSelectParams::allow_custom`] was `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_value: Option<String>,
    /// Whether the picker was dismissed or could not be shown.
    #[serde(default)]
    pub cancelled: bool,
    /// Whether the host does not support interactive selection overlays (for example headless or
    /// ACP hosts).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
}

impl HostSelectResult {
    /// Returns a result indicating the user dismissed the picker without selecting an item.
    #[must_use]
    pub const fn cancelled() -> Self {
        Self {
            selected_id: None,
            custom_value: None,
            cancelled: true,
            unsupported: false,
        }
    }

    /// Returns a result indicating the host does not support interactive pickers.
    #[must_use]
    pub const fn unsupported() -> Self {
        Self {
            selected_id: None,
            custom_value: None,
            cancelled: true,
            unsupported: true,
        }
    }
}

/// Parameters for the standardized `host/list_commands` callback request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostListCommandsParams {
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Live slash command entry returned by `host/list_commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCommandInfo {
    /// Canonical command name without the leading prefix (for example `"compact"` or
    /// `"ox-stats:stats"`).
    pub name: String,
    /// Short human-readable description.
    pub description: String,
    /// Optional usage string describing expected arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
    /// Whether the command requires arguments when invoked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_args: bool,
    /// Command origin (`"built_in"`, `"plugin:<name>"`, or `"skill"`).
    pub source: String,
    /// Alternative command aliases without the leading prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

/// Live keymap action entry returned by `host/list_commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostActionInfo {
    /// Canonical action identifier (for example `"toggle-expand"`).
    pub id: String,
    /// Short human-readable description.
    pub description: String,
    /// Formatted keybinding shortcut(s), if bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
}

/// Result returned by the host for a `host/list_commands` callback request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostListCommandsResult {
    /// Live slash commands registered in the host.
    #[serde(default)]
    pub commands: Vec<HostCommandInfo>,
    /// Live keymap actions available in interactive hosts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<HostActionInfo>,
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
    /// Peer mailbox message delivery (`host/send_message`).
    SendMessage(HostSendMessageParams),
    /// Registered mailbox peer discovery (`host/list_peers`).
    ListPeers(HostListPeersParams),
    /// Active standing hook count update (`host/standing_state`).
    StandingState(HostStandingStateParams),
    /// Plugin status notice update or clear (`host/notice`).
    Notice(HostNoticeParams),
    /// Session prompt enqueue (`host/enqueue_prompt`).
    EnqueuePrompt(HostEnqueuePromptParams),
    /// Interactive single-choice picker (`host/select`).
    Select(HostSelectParams),
    /// Live command and keymap action catalog discovery (`host/list_commands`).
    ListCommands(HostListCommandsParams),
}

impl HostRequest {
    /// Parses a standardized `host/*` callback method and JSON params.
    ///
    /// Returns `Ok(None)` for methods outside the standardized `host/*` set, or `Err(RpcError)`
    /// with [`ox_jsonrpc::INVALID_PARAMS`] when a known method receives invalid params.
    pub fn parse(method: &str, params: Value) -> Result<Option<Self>, RpcError> {
        match method {
            HOST_METHOD_LOG => Ok(Some(Self::Log(parse_params(method, params)?))),
            HOST_METHOD_ASK_PERMISSION => {
                Ok(Some(Self::AskPermission(parse_params(method, params)?)))
            }
            HOST_METHOD_INVOKE_TOOL => Ok(Some(Self::InvokeTool(parse_params(method, params)?))),
            HOST_METHOD_COMPLETE => Ok(Some(Self::Complete(parse_params(method, params)?))),
            HOST_METHOD_EMIT_HINT => Ok(Some(Self::EmitHint(parse_params(method, params)?))),
            HOST_METHOD_SEND_MESSAGE => Ok(Some(Self::SendMessage(parse_params(method, params)?))),
            HOST_METHOD_LIST_PEERS => Ok(Some(Self::ListPeers(parse_optional_params(
                method, params,
            )?))),
            HOST_METHOD_STANDING_STATE => {
                Ok(Some(Self::StandingState(parse_params(method, params)?)))
            }
            HOST_METHOD_NOTICE => Ok(Some(Self::Notice(parse_params(method, params)?))),
            HOST_METHOD_ENQUEUE_PROMPT => {
                Ok(Some(Self::EnqueuePrompt(parse_params(method, params)?)))
            }
            HOST_METHOD_SELECT => Ok(Some(Self::Select(parse_params(method, params)?))),
            HOST_METHOD_LIST_COMMANDS => Ok(Some(Self::ListCommands(parse_optional_params(
                method, params,
            )?))),
            _ => Ok(None),
        }
    }
}

const fn default_true() -> bool {
    true
}
