//! Canonical plugin protocol constants, wire DTOs, and host callback parser.

mod auth;
mod commands;
mod hooks;
mod host;
mod manifest;
mod messages;
mod tasks;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ox_jsonrpc::{CANCEL_REQUEST_METHOD, CancelRequestParams, REQUEST_CANCELLED};

pub use self::auth::{
    AUTH_REQUIRED_ERROR_CODE, AuthAccountParams, AuthChallengeParams, AuthLoginParams,
    AuthLoginResult, AuthLogoutResult, AuthResolveParams, AuthResolveResult, AuthStatusResult,
    METHOD_AUTH_CHALLENGE, METHOD_AUTH_LOGIN, METHOD_AUTH_LOGOUT, METHOD_AUTH_RESOLVE,
    METHOD_AUTH_STATUS, ProviderWireHints,
};
pub use self::commands::{
    CommandInvokeParams, CommandListResult, ContextUsageDelta, PluginCommand, PluginCommandArg,
    PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode, ReconciledSessionContext,
    SessionContextSnapshot,
};
pub use self::hooks::{
    HookErrorPolicy, HookEvent, HookInput, HookSpecificOutput, HookUsage, PermissionHookStage,
    PluginHookResult, PluginHookSubscription, SESSION_END_REASON_CLOSE,
};
pub use self::host::{
    EnqueueDelivery, HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_COMMANDS,
    HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_SELECT,
    HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE, HostActionInfo, HostAskPermissionParams,
    HostAskPermissionResult, HostCommandInfo, HostCompleteParams, HostCompleteResult,
    HostEmitHintResult, HostEnqueuePromptParams, HostEnqueuePromptResult, HostInvokeToolParams,
    HostInvokeToolResult, HostListCommandsParams, HostListCommandsResult, HostListPeersParams,
    HostListPeersResult, HostLogLevel, HostLogParams, HostNoticeParams, HostRequest,
    HostSelectItem, HostSelectParams, HostSelectResult, HostSendMessageParams,
    HostSendMessageResult, HostStandingStateParams, PeerSessionInfo, PluginNoticeSeverity,
};
pub use self::manifest::{
    DEFAULT_PLUGIN_TIMEOUT_MS, HostCapabilities, InitializeParams, METHOD_SERVICE_RESTART,
    METHOD_STATS_SUMMARY, NegotiatedProtocol, PROTOCOL_VERSION, PluginCapabilities,
    PluginDiagnostic, PluginDiagnosticStatus, PluginManifest, PluginServiceState,
    PluginServiceStatus, ProtocolVersionMismatch, SUPPORTED_PROTOCOL_VERSIONS,
    ServiceRestartParams, ServiceRestartResult, negotiate_protocol,
};
pub use self::messages::{WireAttachmentSource, WireContentBlock, WireMessage, WireRole};
pub use self::tasks::{
    METHOD_TASK_CANCEL, METHOD_TASK_DETACH, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT,
    METHOD_TASK_STARTED, TaskCancelParams, TaskCancelResult, TaskDetachParams, TaskDetachResult,
    TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams,
};

/// Host request method sent to query inline composer ghost-text suggestions.
pub const METHOD_PROMPT_SUGGEST: &str = "prompt/suggest";

/// Wire-neutral reasoning effort level requested from a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Disable reasoning / thinking.
    Off,
    /// Low reasoning budget for fast responses.
    Low,
    /// Balanced reasoning budget.
    Medium,
    /// Deep reasoning budget.
    High,
    /// Extra-high reasoning budget.
    Xhigh,
    /// Maximum reasoning budget supported by the provider.
    Max,
}

impl ReasoningEffort {
    /// All reasoning effort levels in ascending order.
    pub const ALL: &[Self] = &[
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        };
        f.write_str(label)
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(format!(
                "invalid reasoning effort `{other}`: expected one of off, low, medium, high, xhigh, max"
            )),
        }
    }
}

/// Input media modality accepted by a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InputModality {
    /// Plain text input.
    Text,
    /// Raster or vector image input.
    Image,
    /// PDF document input.
    Pdf,
    /// Audio input.
    Audio,
    /// Video input.
    Video,
}

/// Kind of interactive input wait reported on [`HookEvent::PromptWait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PromptWaitKind {
    /// Agent finished a turn and the composer is idle awaiting the next user prompt.
    IdlePrompt,
    /// Interactive tool permission confirmation dialog is open awaiting user approval.
    PermissionConfirm,
}

/// Decision returned by a permission hook or fallback permission handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Allow the tool call to proceed without prompting.
    Allow,
    /// Deny and block the tool call.
    Deny,
    /// Defer to user approval or the fallback permission handler.
    Ask,
}

/// Execution and approval posture for an agent session.
///
/// Transitions are restricted to direct human input: the model cannot mutate [`SessionMode`]
/// directly and may only request leaving [`SessionMode::Plan`] via `exit_plan_mode` for user
/// confirmation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    /// Classifier-driven posture: delegates mutating tool approvals to active permission
    /// classifiers and `PermissionRequest` hooks, safely degrading to user confirmation when no
    /// decisive decision is returned.
    Auto,
    /// Read-only planning posture: restricts available tools to `read_only` specs, injects
    /// planning guidance, and exposes `exit_plan_mode` for user-confirmed handoff.
    Plan,
    /// Safe default when no permission classifier is active: allows read-only tools and prompts
    /// for confirmation before executing mutating tools unless a `PermissionRequest` hook
    /// explicitly allows or denies them.
    #[default]
    Manual,
    /// Unattended bypass posture: bypasses `PermissionRequest` checks while still running
    /// `PreToolUse` safety hooks.
    Yolo,
}

impl SessionMode {
    /// All [`SessionMode`] variants in `Shift+Tab` cycle order with a permission classifier.
    pub const ALL: &[Self] = &[Self::Auto, Self::Plan, Self::Manual, Self::Yolo];

    /// Available [`SessionMode`] variants in `Shift+Tab` cycle order when no permission classifier
    /// is active.
    pub const WITHOUT_CLASSIFIER: &[Self] = &[Self::Manual, Self::Plan, Self::Yolo];

    /// Returns the default [`SessionMode`] given whether a permission classifier is active.
    #[must_use]
    pub const fn default_for_classifier(has_classifier: bool) -> Self {
        if has_classifier {
            Self::Auto
        } else {
            Self::Manual
        }
    }

    /// Returns the selectable [`SessionMode`] variants in cycle and picker order.
    #[must_use]
    pub const fn available(has_classifier: bool) -> &'static [Self] {
        if has_classifier {
            Self::ALL
        } else {
            Self::WITHOUT_CLASSIFIER
        }
    }

    /// Advances to the next mode in [`Self::ALL`] order, wrapping back to the first variant.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Plan,
            Self::Plan => Self::Manual,
            Self::Manual => Self::Yolo,
            Self::Yolo => Self::Auto,
        }
    }

    /// Advances to the next selectable mode given whether a permission classifier is active.
    #[must_use]
    pub const fn next_for_classifier(self, has_classifier: bool) -> Self {
        if has_classifier {
            return self.next();
        }
        match self {
            Self::Manual => Self::Plan,
            Self::Plan => Self::Yolo,
            Self::Yolo | Self::Auto => Self::Manual,
        }
    }

    /// Returns the lowercase canonical identifier for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::Manual => "manual",
            Self::Yolo => "yolo",
        }
    }

    /// Returns the human-readable display label for this mode.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Plan => "Plan",
            Self::Manual => "Manual",
            Self::Yolo => "YOLO",
        }
    }

    /// Returns a concise one-line description shown in the `/mode` selector.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Auto => "Permission classifiers and hooks approve, deny, or ask",
            Self::Plan => "Read-only tools with planning guidance. Confirms before exiting",
            Self::Manual => "Prompt for confirmation before running non-read-only tools",
            Self::Yolo => "Bypass permission checks (high-contrast warning active)",
        }
    }
}

impl fmt::Display for SessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionMode {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            "manual" => Ok(Self::Manual),
            "yolo" => Ok(Self::Yolo),
            other => Err(format!(
                "unknown session mode `{other}`: expected one of auto, plan, manual, yolo"
            )),
        }
    }
}

/// A single named section within a system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSection {
    /// Stable section identifier (for example `identity`, `tools`, `skills`, `instructions`).
    pub name: String,
    /// Markdown or plain-text body rendered for this section.
    pub content: String,
}

impl PromptSection {
    /// Constructs a named prompt section.
    pub fn new(name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            content: content.into(),
        }
    }
}

/// Wire-neutral declaration of a tool advertised by a plugin or exposed to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire DTO mirrors independent JSON boolean tool metadata flags"
)]
pub struct ToolDefinition {
    /// Unique tool name.
    pub name: String,
    /// Natural-language description of what the tool does.
    pub description: String,
    /// JSON Schema describing the tool's input object.
    pub input_schema: Value,
    /// When `true`, the full schema is omitted from model requests until explicitly loaded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    /// When `true`, the tool does not modify state and stays available under `read_only` filtering.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// When `true`, invocations of this tool may run concurrently with other `parallel_safe`
    /// tool calls (including concurrent calls to the same tool) within the same assistant turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parallel_safe: bool,
    /// When `true`, foreground invocations of this tool can be promoted to background execution
    /// via `task/detach`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backgroundable: bool,
    /// When `true`, the tool is excluded from the root agent and exposed only to spawned subagents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent_only: bool,
    /// Optional argument key whose value summarizes a tool invocation in UI headers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_arg: Option<String>,
}

/// Configuration for a single long-lived stdio JSON-RPC plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Optional `initialize` handshake timeout in milliseconds (defaults to [`Self::timeout_ms`]
    /// when positive or [`DEFAULT_PLUGIN_TIMEOUT_MS`] otherwise, or `0` to disable the host-side
    /// `initialize` timeout for plugins that enforce their own startup budgets).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_timeout_ms: Option<u64>,
    /// Additional environment variables passed to the plugin process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional plugin-specific configuration forwarded verbatim in `initialize`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
}

impl PluginConfig {
    /// Returns whether this plugin is enabled (defaults to `true` when unset).
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Returns the effective per-RPC timeout duration for this plugin, or `None` when
    /// [`Self::timeout_ms`] is `Some(0)` (unbounded per-RPC timeout).
    pub fn timeout(&self) -> Option<Duration> {
        match self.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms)),
            None => Some(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)),
        }
    }

    /// Returns the effective `initialize` handshake timeout for this plugin, or `None` when
    /// [`Self::startup_timeout_ms`] is `Some(0)` (delegating startup deadlines to the plugin).
    pub fn startup_timeout(&self) -> Option<Duration> {
        match self.startup_timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms)),
            None => Some(
                self.timeout()
                    .unwrap_or_else(|| Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)),
            ),
        }
    }
}

/// Parameters sent to a plugin when querying dynamic system prompt sections via `prompt/sections`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSectionsParams {
    /// Optional working directory for the current session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Whether the host trusts `cwd` to load project-local instructions or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Optional pinned context identifiers requested for preload (for example subagent profile
    /// skill names).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_context: Vec<String>,
}

/// Result returned by a plugin in response to `prompt/sections`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSectionsResult {
    /// Dynamic system prompt sections returned by the plugin.
    #[serde(default)]
    pub sections: Vec<PromptSection>,
    /// Context tags preloaded into the session by the returned prompt sections.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tags: Vec<String>,
}

/// Parameters sent to a plugin when requesting inline composer ghost-text via `prompt/suggest`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSuggestParams {
    /// Current composer draft text.
    pub draft: String,
    /// Cursor byte offset within `draft`.
    pub cursor: usize,
    /// Optional working directory for the active session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Optional active session identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by a plugin in response to `prompt/suggest`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSuggestResult {
    /// Optional single-line suffix or full draft completion for the composer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Parameters sent to a plugin when converting an attachment via `attachment/convert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Result returned by a plugin in response to `attachment/convert`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AttachmentConvertResult {
    /// Wire-neutral content blocks replacing the unsupported attachment.
    #[serde(default)]
    pub blocks: Vec<WireContentBlock>,
}

/// Contextual TUI hint advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CompactionRpcParams {
    /// Older conversation messages selected for summarization.
    pub messages: Vec<WireMessage>,
    /// Unwrapped prior compaction summary prose when performing an incremental compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<String>,
    /// Sorted file paths modified before this compaction (carried from a prior compaction).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_modified_files: Vec<String>,
    /// Sorted file paths read before this compaction (carried from a prior compaction).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_read_files: Vec<String>,
    /// Optional user-supplied focus instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    /// Optional guidance injected by `PreCompact` hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_guidance: Option<String>,
    /// Compaction trigger (`"manual"` or `"auto"`).
    #[serde(default)]
    pub trigger: String,
    /// Active wire model identifier.
    #[serde(default)]
    pub model: String,
    /// Active workspace directory used for prompt resolution and `{{cwd}}` rendering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Whether the host trusts `cwd` to load project-local compaction prompts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Optional custom compaction prompt file path from `[compaction].prompt_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_file: Option<PathBuf>,
    /// Optional inline compaction prompt override from `[compaction].prompt`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_override: Option<String>,
    /// Optional instructions appended after the resolved compaction prompt from
    /// `[compaction].compact_prompt_append`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_append: Option<String>,
    /// Optional active session identifier forwarded by the host for multi-session callback routing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by a compaction plugin in response to `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CompactionRpcResult {
    /// Plain summarized conversation prose replacing the compacted prefix.
    pub summary: String,
    /// Sorted file paths modified during the compacted prefix and any prior compaction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified_files: Vec<String>,
    /// Sorted file paths read without modification during the compacted prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_files: Vec<String>,
}

/// Aggregation window for `stats/summary` queries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum StatsWindow {
    /// Current local calendar day (midnight to next local midnight).
    #[default]
    #[serde(rename = "today")]
    Today,
    /// Trailing 7 days.
    #[serde(rename = "7d")]
    Days7,
    /// Trailing 30 days.
    #[serde(rename = "30d")]
    Days30,
    /// All recorded usage history.
    #[serde(rename = "all")]
    All,
}

/// Parameters for the `stats/summary` host request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatsSummaryParams {
    /// Time window to aggregate (`"today"` by default).
    #[serde(default)]
    pub window: StatsWindow,
    /// Optional session identifier filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional workspace or project root filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

/// Usage and spend summary returned by a plugin in response to `stats/summary`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatsSummaryResult {
    /// Aggregation window covered by this summary.
    pub window: StatsWindow,
    /// Local calendar date (`YYYY-MM-DD`) when `window` is `today`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Number of recorded turns matching the window and filters.
    pub turns: u64,
    /// Cumulative estimated spend in USD, or `None` when matching turns have no pricing data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Cumulative input tokens across matching turns.
    pub input_tokens: u64,
    /// Cumulative output tokens across matching turns.
    pub output_tokens: u64,
    /// Next local midnight rollover timestamp in Unix epoch milliseconds when `window` is `today`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
}

/// Parameters for the `tool/call` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ToolCallParams {
    /// Tool name.
    pub name: String,
    /// JSON arguments passed to the tool.
    #[serde(default = "default_tool_arguments")]
    pub arguments: Value,
    /// Optional working directory forwarded by the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Whether the host trusts `cwd` to load project-local state or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Optional active session identifier forwarded by the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional calling agent identifier forwarded by the host (for example `"root"`,
    /// `"subagent-1"`, or `"teammate:reviewer"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// Pre-edit file snapshot metadata returned by a mutating tool in [`ToolCallResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FileChangeSnapshot {
    /// Canonical path of the mutated file on disk.
    pub path: PathBuf,
    /// Whether the file existed prior to the mutation.
    pub existed: bool,
    /// Temporary file path holding the pre-edit bytes when captured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_pre_path: Option<PathBuf>,
    /// Pre-edit file size in bytes when the file existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_size_bytes: Option<u64>,
    /// Pre-edit file permission mode bits when the file existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_mode: Option<u32>,
    /// Whether the pre-edit file exceeded the snapshot size limit and was not captured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub oversized: bool,
    /// Lowercase hex SHA-256 digest of the committed post-edit bytes.
    pub post_sha256: String,
}

/// Result payload for the `tool/call` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ToolCallResult {
    /// Text output returned to the model.
    pub content: String,
    /// Whether the tool reported an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Optional opaque structured presentation payload for UI hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    /// Pre-edit file snapshots recorded by mutating tools during this call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<FileChangeSnapshot>,
    /// Context tags introduced into the session by this tool result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tags: Vec<String>,
}

fn default_tool_arguments() -> Value {
    Value::Object(serde_json::Map::new())
}

#[cfg(test)]
mod tests;
