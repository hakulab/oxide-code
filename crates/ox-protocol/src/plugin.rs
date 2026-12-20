//! Canonical plugin protocol constants, wire DTOs, and host callback parser.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use ox_jsonrpc::{RpcError, parse_optional_params, parse_params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ox_jsonrpc::{CANCEL_REQUEST_METHOD, CancelRequestParams, REQUEST_CANCELLED};

/// Plugin protocol version negotiated during `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// All plugin protocol versions supported by this host build.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[u32] = &[PROTOCOL_VERSION];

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

/// Standardized host callback method for delivering a peer message through the active mailbox.
pub const HOST_METHOD_SEND_MESSAGE: &str = "host/send_message";

/// Standardized host callback method for listing registered peers in the active mailbox.
pub const HOST_METHOD_LIST_PEERS: &str = "host/list_peers";

/// Plugin notification method emitted when a background task starts.
pub const METHOD_TASK_STARTED: &str = "task/started";

/// Plugin notification method emitted when a background task produces output.
pub const METHOD_TASK_OUTPUT: &str = "task/output";

/// Plugin notification method emitted when a background task finishes.
pub const METHOD_TASK_FINISHED: &str = "task/finished";

/// Host request method sent to cancel an active background task.
pub const METHOD_TASK_CANCEL: &str = "task/cancel";

/// Host request method sent to restart a single named sub-service managed by a plugin.
pub const METHOD_SERVICE_RESTART: &str = "service/restart";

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

/// Lifecycle event at which a command or plugin hook executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum HookEvent {
    /// Fired when an agent session starts.
    SessionStart,
    /// Fired before a user prompt is sent to the model. May block or inject context.
    UserPromptSubmit,
    /// Fired before a tool call executes. May block, modify input, or inject context.
    PreToolUse,
    /// Fired to decide whether a tool call is permitted. May allow, deny, or ask.
    PermissionRequest,
    /// Fired after a tool call finishes executing.
    PostToolUse,
    /// Fired before conversation compaction runs. May inject compaction guidance.
    PreCompact,
    /// Fired when a spawned subagent finishes executing.
    SubagentStop,
    /// Fired after each model turn completes.
    TurnEnd,
    /// Fired when the agent loop finishes.
    Stop,
    /// Fired when the interactive UI transitions to waiting for user input.
    PromptWait,
    /// Fired when an agent session ends.
    SessionEnd,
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
    /// All [`SessionMode`] variants in `Shift+Tab` cycle order when a permission classifier is
    /// active.
    pub const ALL: &[Self] = &[Self::Auto, Self::Plan, Self::Manual, Self::Yolo];

    /// Available [`SessionMode`] variants in `Shift+Tab` cycle order when no permission classifier
    /// is active.
    pub const WITHOUT_CLASSIFIER: &[Self] = &[Self::Manual, Self::Plan, Self::Yolo];

    /// Returns the default [`SessionMode`] for a session given whether a permission classifier is
    /// active.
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

/// Policy controlling how hook execution errors are handled on blocking-capable events.
///
/// Honored on [`HookEvent::UserPromptSubmit`], [`HookEvent::PreToolUse`],
/// [`HookEvent::PermissionRequest`], and [`HookEvent::Stop`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HookErrorPolicy {
    /// Fail open and allow the operation to proceed (default).
    #[default]
    Allow,
    /// Fail closed and block the operation as if the hook exited with code `2`.
    Block,
}

/// Optional structured output parsed from a hook's stdout JSON or `hook/invoke` response.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HookSpecificOutput {
    /// Optional replacement tool input JSON (honored on [`HookEvent::PreToolUse`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_input: Option<Value>,
    /// Optional additional context or system message from the hook.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,
    /// Optional permission decision (honored on [`HookEvent::PermissionRequest`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_decision: Option<PermissionDecision>,
    /// Optional human-readable reason for [`Self::permission_decision`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_decision_reason: Option<String>,
}

/// Token usage and optional cost summary attached to [`HookEvent::TurnEnd`] payloads.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HookUsage {
    /// Prompt tokens billed at full input rate.
    #[serde(default)]
    pub input_tokens: u64,
    /// Generated output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Prompt tokens served from provider cache.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt tokens written to provider cache.
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Reasoning / thinking tokens billed by the provider.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Estimated turn cost in USD, when model pricing is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// Structured JSON payload delivered to a command hook on stdin or a plugin via `hook/invoke`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HookInput {
    /// Lifecycle event name.
    pub event: HookEvent,
    /// Working directory for the current agent session.
    pub cwd: PathBuf,
    /// Whether the host trusts `cwd` to load project-local state or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Active session identifier, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Active session execution and approval posture, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<SessionMode>,
    /// User prompt text, when firing [`HookEvent::UserPromptSubmit`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Tool name, when the event is tool-related.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Tool input arguments, when the event is tool-related.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<Value>,
    /// Whether the invoked tool is declared read-only, when the event is tool-related.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_read_only: Option<bool>,
    /// Tool output content, when firing [`HookEvent::PostToolUse`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<String>,
    /// Whether the tool execution reported an error, when firing [`HookEvent::PostToolUse`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_is_error: Option<bool>,
    /// Optional reason or context attached to [`HookEvent::PermissionRequest`] or
    /// [`HookEvent::PromptWait`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Compaction trigger (`"manual"` or `"auto"`), when firing [`HookEvent::PreCompact`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// Optional user-supplied focus instructions, when firing [`HookEvent::PreCompact`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// 1-based turn counter, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    /// Latest assistant text message, when firing [`HookEvent::PostToolUse`], [`HookEvent::Stop`],
    /// or [`HookEvent::SubagentStop`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<String>,
    /// Number of times a [`HookEvent::Stop`] hook has already blocked completion in this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_block_count: Option<usize>,
    /// Kind of interactive input wait, when firing [`HookEvent::PromptWait`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_kind: Option<PromptWaitKind>,
    /// Active model identifier, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Active provider name, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Token usage and optional cost summary, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<HookUsage>,
    /// Elapsed wall-clock duration in milliseconds, when firing [`HookEvent::TurnEnd`] or
    /// [`HookEvent::PostToolUse`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Elapsed time to first streamed text or reasoning token in milliseconds, when firing
    /// [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// Whether the turn ended in an error, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl HookInput {
    /// Constructs a [`HookEvent::SessionStart`] payload.
    pub fn session_start(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::SessionStart, cwd)
    }

    /// Constructs a [`HookEvent::UserPromptSubmit`] payload.
    pub fn user_prompt_submit(cwd: impl Into<PathBuf>, prompt: impl Into<String>) -> Self {
        Self {
            prompt: Some(prompt.into()),
            ..Self::bare(HookEvent::UserPromptSubmit, cwd)
        }
    }

    /// Constructs a [`HookEvent::PreToolUse`] payload.
    pub fn pre_tool_use(
        cwd: impl Into<PathBuf>,
        tool_name: impl Into<String>,
        tool_input: Value,
    ) -> Self {
        Self {
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            ..Self::bare(HookEvent::PreToolUse, cwd)
        }
    }

    /// Constructs a [`HookEvent::PermissionRequest`] payload.
    pub fn permission_request(
        cwd: impl Into<PathBuf>,
        tool_name: impl Into<String>,
        tool_input: Value,
        reason: Option<String>,
    ) -> Self {
        Self {
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            reason,
            ..Self::bare(HookEvent::PermissionRequest, cwd)
        }
    }

    /// Constructs a [`HookEvent::PostToolUse`] payload.
    pub fn post_tool_use(
        cwd: impl Into<PathBuf>,
        tool_name: impl Into<String>,
        tool_input: Value,
        tool_output: impl Into<String>,
        tool_is_error: bool,
    ) -> Self {
        Self {
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            tool_output: Some(tool_output.into()),
            tool_is_error: Some(tool_is_error),
            ..Self::bare(HookEvent::PostToolUse, cwd)
        }
    }

    /// Constructs a [`HookEvent::PreCompact`] payload.
    pub fn pre_compact(
        cwd: impl Into<PathBuf>,
        session_id: Option<String>,
        trigger: Option<String>,
        custom_instructions: Option<String>,
    ) -> Self {
        Self {
            session_id,
            trigger,
            custom_instructions,
            ..Self::bare(HookEvent::PreCompact, cwd)
        }
    }

    /// Constructs a [`HookEvent::SubagentStop`] payload.
    pub fn subagent_stop(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::SubagentStop, cwd)
    }

    /// Constructs a [`HookEvent::TurnEnd`] payload.
    pub fn turn_end(cwd: impl Into<PathBuf>, turn: usize) -> Self {
        Self {
            turn: Some(turn),
            ..Self::bare(HookEvent::TurnEnd, cwd)
        }
    }

    /// Constructs a [`HookEvent::Stop`] payload.
    pub fn stop(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::Stop, cwd)
    }

    /// Constructs a [`HookEvent::PromptWait`] payload.
    pub fn prompt_wait(
        cwd: impl Into<PathBuf>,
        session_id: Option<String>,
        wait_kind: PromptWaitKind,
    ) -> Self {
        Self {
            session_id,
            wait_kind: Some(wait_kind),
            ..Self::bare(HookEvent::PromptWait, cwd)
        }
    }

    /// Constructs a [`HookEvent::PromptWait`] payload for a permission confirmation prompt.
    pub fn prompt_wait_permission(
        cwd: impl Into<PathBuf>,
        session_id: Option<String>,
        tool_name: impl Into<String>,
        tool_input: Value,
        reason: Option<String>,
    ) -> Self {
        Self {
            session_id,
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            reason,
            wait_kind: Some(PromptWaitKind::PermissionConfirm),
            ..Self::bare(HookEvent::PromptWait, cwd)
        }
    }

    /// Constructs a [`HookEvent::SessionEnd`] payload.
    pub fn session_end(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::SessionEnd, cwd)
    }

    /// Attaches workspace trust state for `cwd` to this hook payload.
    #[must_use]
    pub const fn with_trusted(mut self, trusted: Option<bool>) -> Self {
        self.trusted = trusted;
        self
    }

    /// Attaches an active session identifier to this hook payload.
    #[must_use]
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// Attaches the active [`SessionMode`] to this hook payload.
    #[must_use]
    pub const fn with_session_mode(mut self, session_mode: SessionMode) -> Self {
        self.session_mode = Some(session_mode);
        self
    }

    /// Attaches whether the invoked tool is declared read-only to this hook payload.
    #[must_use]
    pub const fn with_tool_read_only(mut self, read_only: Option<bool>) -> Self {
        self.tool_read_only = read_only;
        self
    }

    /// Attaches the latest assistant text message to this hook payload.
    #[must_use]
    pub fn with_last_assistant_message(mut self, message: Option<String>) -> Self {
        self.last_assistant_message = message;
        self
    }

    /// Attaches the current `Stop` block count to this hook payload.
    #[must_use]
    pub const fn with_stop_block_count(mut self, count: usize) -> Self {
        self.stop_block_count = Some(count);
        self
    }

    /// Attaches the active model identifier to this hook payload.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Attaches the active provider name to this hook payload.
    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider;
        self
    }

    /// Attaches token usage and optional cost metrics to this hook payload.
    #[must_use]
    pub fn with_usage(mut self, usage: Option<HookUsage>) -> Self {
        self.usage = usage;
        self
    }

    /// Attaches elapsed wall-clock duration in milliseconds to this hook payload.
    #[must_use]
    pub const fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }

    /// Attaches elapsed time to first token in milliseconds to this hook payload.
    #[must_use]
    pub const fn with_ttft_ms(mut self, ttft_ms: Option<u64>) -> Self {
        self.ttft_ms = ttft_ms;
        self
    }

    /// Attaches whether the turn ended in an error to this hook payload.
    #[must_use]
    pub const fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = Some(is_error);
        self
    }

    fn bare(event: HookEvent, cwd: impl Into<PathBuf>) -> Self {
        Self {
            event,
            cwd: cwd.into(),
            trusted: None,
            session_id: None,
            session_mode: None,
            prompt: None,
            tool_name: None,
            tool_input: None,
            tool_read_only: None,
            tool_output: None,
            tool_is_error: None,
            reason: None,
            trigger: None,
            custom_instructions: None,
            turn: None,
            last_assistant_message: None,
            stop_block_count: None,
            wait_kind: None,
            model: None,
            provider: None,
            usage: None,
            duration_ms: None,
            ttft_ms: None,
            is_error: None,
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

/// Argument declaration for a plugin-provided slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Result returned by a plugin in response to `command/list`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CommandListResult {
    /// Slash commands currently provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
}

/// Parameters sent to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CommandInvokeParams {
    /// Command name (without leading slash).
    pub name: String,
    /// Raw argument string supplied after the command name.
    #[serde(default)]
    pub args: String,
    /// Runtime session and frontend render context.
    #[serde(default)]
    pub context: PluginCommandContext,
    /// Whether the host trusts `context.cwd` to load project-local state or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
}

/// How the host should present or handle output returned by `command/invoke`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
    /// Auto-compaction threshold percentage (`0..=100`), when enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_pct: Option<u8>,
    /// Effective auto-compaction threshold in tokens, when enabled and context window is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_threshold_tokens: Option<u64>,
    /// Estimated tokens occupied by the active system prompt.
    #[serde(default)]
    pub system_tokens: u64,
    /// Estimated tokens occupied by instruction sections (`AGENTS.md`, base system prompt, and
    /// other non-skill, non-MCP sections).
    #[serde(default)]
    pub instructions_tokens: u64,
    /// Estimated tokens occupied by the `skills` system prompt section.
    #[serde(default)]
    pub skills_tokens: u64,
    /// Estimated tokens occupied by MCP / tool index system prompt sections.
    #[serde(default)]
    pub mcp_index_tokens: u64,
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
    /// Cumulative uncached input tokens reported across turns in the active session.
    #[serde(default)]
    pub session_input_tokens: u64,
    /// Cumulative prompt-cache read tokens reported across turns in the active session.
    #[serde(default)]
    pub session_cache_read_tokens: u64,
    /// Cumulative prompt-cache write tokens reported across turns in the active session.
    #[serde(default)]
    pub session_cache_write_tokens: u64,
}

/// Runtime context passed to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommandContext {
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
    /// Optional frontend render context (viewport dimensions, glyphs, theme, ANSI palette).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render: Option<Value>,
}

/// Rendered output returned by a plugin in response to `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommandOutput {
    /// Rendered prompt or text returned by the command.
    pub content: String,
    /// Optional short description of the rendered command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Presentation or dispatch mode for [`Self::content`] (defaults to `markdown`).
    #[serde(default)]
    pub mode: PluginCommandOutputMode,
    /// Optional opaque frontend view payload rendered by UI hosts when supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
}

/// Lifecycle hook subscription advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginHookSubscription {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional exact names or `globset` patterns, such as `["write", "edit", "github__*"]`.
    /// Matches `tool_name` on tool events and `wait_kind` on [`HookEvent::PromptWait`].
    /// Empty or containing `"*"` matches all invocations of [`Self::event`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
    /// Error handling policy for blocking-capable events (defaults to [`HookErrorPolicy::Allow`]).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
}

/// Result returned by a plugin in response to `hook/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSectionsParams {
    /// Optional working directory for the current session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Whether the host trusts `cwd` to load project-local instructions or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
}

/// Result returned by a plugin in response to `prompt/sections`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PromptSectionsResult {
    /// Dynamic system prompt sections returned by the plugin.
    #[serde(default)]
    pub sections: Vec<PromptSection>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(bound(deserialize = "B: Deserialize<'de>"))]
pub struct AttachmentConvertResult<B = Value> {
    /// Wire-neutral content blocks replacing the unsupported attachment.
    #[serde(default)]
    pub blocks: Vec<B>,
}

impl<B> Default for AttachmentConvertResult<B> {
    fn default() -> Self {
        Self { blocks: Vec::new() }
    }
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
pub struct CompactionRpcParams<M = Value> {
    /// Older conversation messages selected for summarization.
    pub messages: Vec<M>,
    /// Unwrapped prior compaction summary prose when performing an incremental compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<String>,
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
}

/// Result returned by a compaction plugin in response to `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CompactionRpcResult {
    /// Plain summarized conversation prose replacing the compacted prefix.
    pub summary: String,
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

fn default_tool_arguments() -> Value {
    Value::Object(serde_json::Map::new())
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
}

/// Parameters for the `task/started` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskStartedParams {
    /// Plugin-local unique identifier for the background task.
    pub task_id: String,
    /// Short task kind identifier (for example `"bash"`).
    pub kind: String,
    /// Concise display label for the task.
    pub label: String,
    /// Optional human-readable description of the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional path to the task's log or output file on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<PathBuf>,
    /// Optional identifier of the agent that started the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// Output stream identifier for `task/output` notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TaskOutputStream {
    /// Standard output stream.
    Stdout,
    /// Standard error stream.
    Stderr,
}

/// Parameters for the `task/output` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskOutputParams {
    /// Plugin-local identifier of the background task.
    pub task_id: String,
    /// Stream from which the chunk originated.
    pub stream: TaskOutputStream,
    /// Incremental UTF-8 output chunk.
    pub chunk: String,
}

/// Terminal state reported by a `task/finished` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TaskFinalState {
    /// Task exited successfully.
    Completed,
    /// Task exited with an error or non-zero status.
    Failed,
    /// Task was cancelled before completion.
    Cancelled,
}

/// Parameters for the `task/finished` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskFinishedParams {
    /// Plugin-local identifier of the background task.
    pub task_id: String,
    /// Terminal state of the task.
    pub state: TaskFinalState,
    /// Optional process exit code when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Optional short summary of the task outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Parameters for the `task/cancel` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelParams {
    /// Plugin-local identifier of the background task to cancel.
    pub task_id: String,
}

/// Result returned by a plugin in response to `task/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelResult {
    /// Whether an active task with the given identifier was found and cancelled.
    pub cancelled: bool,
}

/// Host-side capabilities advertised to a plugin during `initialize`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCapabilities {
    /// Whether the host sends `$/cancelRequest` notifications for cancelled in-flight RPCs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancellation: bool,
    /// Standardized `host/*` callback methods handled by the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_callbacks: Vec<String>,
}

impl HostCapabilities {
    /// Returns the default v1 host capabilities supported by `ox-core`.
    pub fn v1_default() -> Self {
        Self {
            cancellation: true,
            host_callbacks: vec![
                HOST_METHOD_ASK_PERMISSION.to_owned(),
                HOST_METHOD_COMPLETE.to_owned(),
                HOST_METHOD_EMIT_HINT.to_owned(),
                HOST_METHOD_INVOKE_TOOL.to_owned(),
                HOST_METHOD_LIST_PEERS.to_owned(),
                HOST_METHOD_LOG.to_owned(),
                HOST_METHOD_SEND_MESSAGE.to_owned(),
            ],
        }
    }

    /// Returns `true` when no capabilities are advertised.
    pub fn is_empty(&self) -> bool {
        !self.cancellation && self.host_callbacks.is_empty()
    }
}

/// Parameters sent by the host in the `initialize` handshake request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct InitializeParams {
    /// Preferred plugin protocol version proposed by the host. Defaults to [`PROTOCOL_VERSION`].
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    /// All plugin protocol versions supported by the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocol_versions: Vec<u32>,
    /// Host capabilities advertised to the plugin during handshake.
    #[serde(default, skip_serializing_if = "HostCapabilities::is_empty")]
    pub capabilities: HostCapabilities,
    /// Opaque plugin configuration forwarded verbatim from `[[plugins]].config`.
    #[serde(default)]
    pub config: Value,
}

const fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// Optional plugin-side protocol capabilities advertised in [`PluginManifest`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire DTO mirrors independent JSON boolean capability flags"
)]
pub struct PluginCapabilities {
    /// Whether the plugin honors `$/cancelRequest` notifications.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancellation: bool,
    /// Whether the plugin implements dynamic `command/list` queries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_commands: bool,
    /// Whether the plugin implements dynamic `prompt/sections` queries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_prompt_sections: bool,
    /// Whether the plugin emits `task/*` notifications and handles `task/cancel` requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_tasks: bool,
    /// Whether the plugin implements `service/restart` for individual managed sub-services.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub service_restart: bool,
    /// Whether the plugin acts as a permission classifier (unlocking [`SessionMode::Auto`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_classifier: bool,
}

impl PluginCapabilities {
    /// Returns `true` when no optional capabilities are advertised.
    pub const fn is_empty(&self) -> bool {
        !self.cancellation
            && !self.dynamic_commands
            && !self.dynamic_prompt_sections
            && !self.background_tasks
            && !self.service_restart
            && !self.permission_classifier
    }
}

/// Health state of a managed sub-service reported by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PluginServiceState {
    /// Service initialized and is serving requests normally.
    Ready,
    /// Service is partially available or operating with warnings.
    Degraded,
    /// Service failed to initialize or is unavailable.
    Failed,
}

/// Status entry for a single sub-service managed by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginServiceStatus {
    /// Stable service identifier within the plugin.
    pub name: String,
    /// Current health state of the service.
    pub state: PluginServiceState,
    /// Optional concise summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional failure or degradation detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parameters for the `service/restart` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ServiceRestartParams {
    /// Stable service identifier matching [`PluginServiceStatus::name`].
    pub name: String,
}

/// Result returned by a plugin in response to `service/restart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ServiceRestartResult {
    /// Updated status of the restarted service.
    pub service: PluginServiceStatus,
    /// Optional refreshed plugin manifest when restarting the service changed tools,
    /// commands, prompt sections, or the full services list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PluginManifest>,
}

/// Capabilities and metadata returned by a plugin in response to `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginManifest {
    /// Plugin identifier.
    pub name: String,
    /// Semantic version string reported by the plugin.
    pub version: String,
    /// Protocol version explicitly selected by the plugin, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// All protocol versions supported by the plugin, when not pinning a single version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocol_versions: Vec<u32>,
    /// Optional protocol capabilities advertised by the plugin.
    #[serde(default, skip_serializing_if = "PluginCapabilities::is_empty")]
    pub capabilities: PluginCapabilities,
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
    /// Status of sub-services managed by this plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<PluginServiceStatus>,
}

impl PluginManifest {
    /// Creates a minimal [`PluginManifest`] for `name` and `version` targeting [`PROTOCOL_VERSION`]
    /// with empty capability and extension lists.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            protocol_version: Some(PROTOCOL_VERSION),
            supported_protocol_versions: Vec::new(),
            capabilities: PluginCapabilities::default(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
            services: Vec::new(),
        }
    }
}

/// Protocol version and capability set agreed upon during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedProtocol {
    /// Negotiated protocol version.
    pub version: u32,
    /// Plugin capabilities advertised in the manifest.
    pub capabilities: PluginCapabilities,
}

/// Error returned when the host and plugin share no compatible protocol version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolVersionMismatch {
    /// Protocol versions supported by the host.
    pub host_versions: Vec<u32>,
    /// Protocol versions advertised by the plugin.
    pub plugin_versions: Vec<u32>,
}

impl fmt::Display for ProtocolVersionMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.plugin_versions.is_empty() {
            write!(
                f,
                "incompatible plugin protocol version: host supports {:?}, plugin advertised no protocol versions",
                self.host_versions
            )
        } else {
            write!(
                f,
                "incompatible plugin protocol version: host supports {:?}, plugin supports {:?}",
                self.host_versions, self.plugin_versions
            )
        }
    }
}

impl std::error::Error for ProtocolVersionMismatch {}

/// Negotiates a shared protocol version and capability set between the host and a plugin manifest.
///
/// Resolution order:
/// 1. If [`PluginManifest::protocol_version`] is `Some(v)`, accepts `v` when present in
///    `host_versions` and rejects otherwise.
/// 2. Else if [`PluginManifest::supported_protocol_versions`] is non-empty, picks the highest
///    version common to both lists and rejects if disjoint.
/// 3. Else rejects because the manifest advertised no protocol version.
pub fn negotiate_protocol(
    host_versions: &[u32],
    manifest: &PluginManifest,
) -> Result<NegotiatedProtocol, ProtocolVersionMismatch> {
    let version = if let Some(v) = manifest.protocol_version {
        if host_versions.contains(&v) {
            v
        } else {
            return Err(ProtocolVersionMismatch {
                host_versions: host_versions.to_vec(),
                plugin_versions: vec![v],
            });
        }
    } else if !manifest.supported_protocol_versions.is_empty() {
        manifest
            .supported_protocol_versions
            .iter()
            .copied()
            .filter(|v| host_versions.contains(v))
            .max()
            .ok_or_else(|| ProtocolVersionMismatch {
                host_versions: host_versions.to_vec(),
                plugin_versions: manifest.supported_protocol_versions.clone(),
            })?
    } else {
        return Err(ProtocolVersionMismatch {
            host_versions: host_versions.to_vec(),
            plugin_versions: Vec::new(),
        });
    };

    Ok(NegotiatedProtocol {
        version,
        capabilities: manifest.capabilities.clone(),
    })
}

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
}

/// Result returned by the host for a `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCompleteResult {
    /// Text generated by the model.
    pub content: String,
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
pub struct HostListPeersParams {}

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
}

impl HostRequest {
    /// Parses a standardized `host/*` callback method and JSON params.
    ///
    /// Returns `Ok(None)` for methods outside the standardized `host/*` set, or `Err(RpcError)`
    /// with [`ox_jsonrpc::INVALID_PARAMS`] when a known method receives invalid params.
    pub fn parse(method: &str, params: Value) -> Result<Option<Self>, RpcError> {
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

            HOST_METHOD_SEND_MESSAGE => {
                parse_params(method, params).map(|parsed| Some(Self::SendMessage(parsed)))
            }

            HOST_METHOD_LIST_PEERS => {
                parse_optional_params(method, params).map(|parsed| Some(Self::ListPeers(parsed)))
            }

            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::str::FromStr as _;
    use std::time::Duration;

    use ox_jsonrpc::INVALID_PARAMS;
    use serde_json::{Value, json};

    use super::{
        CommandInvokeParams, DEFAULT_PLUGIN_TIMEOUT_MS, HOST_METHOD_ASK_PERMISSION,
        HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL,
        HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE, HostAskPermissionParams,
        HostCompleteParams, HostInvokeToolParams, HostListPeersParams, HostListPeersResult,
        HostLogLevel, HostLogParams, HostRequest, HostSendMessageParams, HostSendMessageResult,
        PROTOCOL_VERSION, PeerSessionInfo, PluginCapabilities, PluginCommandContext, PluginConfig,
        PluginHint, PluginManifest, PluginServiceState, PluginServiceStatus, ReasoningEffort,
        ServiceRestartParams, ServiceRestartResult, TaskCancelParams, TaskCancelResult,
        TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams,
        ToolCallParams,
    };

    #[test]
    fn tool_call_params_round_trip_and_default_missing_arguments() {
        let minimal = ToolCallParams {
            name: "echo".into(),
            arguments: json!({}),
            cwd: None,
            trusted: None,
            session_id: None,
            agent_id: None,
        };
        let minimal_json = serde_json::to_value(&minimal).expect("serialize minimal params");
        assert_eq!(minimal_json, json!({ "name": "echo", "arguments": {} }));
        assert_eq!(
            serde_json::from_value::<ToolCallParams>(minimal_json)
                .expect("deserialize minimal params"),
            minimal
        );

        let full = ToolCallParams {
            name: "echo".into(),
            arguments: json!({ "text": "hi" }),
            cwd: Some(PathBuf::from("/workspace")),
            trusted: Some(false),
            session_id: Some("session-1".into()),
            agent_id: Some("root".into()),
        };
        let full_json = serde_json::to_value(&full).expect("serialize full params");
        assert_eq!(
            full_json,
            json!({
                "name": "echo",
                "arguments": { "text": "hi" },
                "cwd": "/workspace",
                "trusted": false,
                "session_id": "session-1",
                "agent_id": "root",
            })
        );
        assert_eq!(
            serde_json::from_value::<ToolCallParams>(full_json).expect("deserialize full params"),
            full
        );

        let name_only: ToolCallParams =
            serde_json::from_str(r#"{"name": "echo"}"#).expect("parse params without arguments");
        assert_eq!(name_only, minimal);
    }

    #[test]
    fn command_invoke_params_round_trip_with_and_without_trusted() {
        let minimal = CommandInvokeParams {
            name: "status".into(),
            args: String::new(),
            context: PluginCommandContext::default(),
            trusted: None,
        };
        let minimal_json = serde_json::to_value(&minimal).expect("serialize minimal command");
        assert!(minimal_json.get("trusted").is_none());
        assert_eq!(
            serde_json::from_value::<CommandInvokeParams>(minimal_json)
                .expect("deserialize minimal command"),
            minimal
        );

        for trusted in [false, true] {
            let params = CommandInvokeParams {
                name: "status".into(),
                args: "brief".into(),
                context: PluginCommandContext::default(),
                trusted: Some(trusted),
            };
            let encoded = serde_json::to_value(&params).expect("serialize command with trust");
            assert_eq!(encoded.get("trusted"), Some(&json!(trusted)));
            let decoded: CommandInvokeParams =
                serde_json::from_value(encoded).expect("deserialize command with trust");
            assert_eq!(decoded, params);
        }
    }

    #[test]
    fn host_send_message_and_list_peers_round_trip() {
        let minimal = HostSendMessageParams {
            to: "reviewer".into(),
            body: "please check diff".into(),
            from: None,
        };
        let minimal_json = serde_json::to_value(&minimal).expect("serialize send params");
        assert!(minimal_json.get("from").is_none());
        let decoded: HostSendMessageParams =
            serde_json::from_value(minimal_json).expect("deserialize send params");
        assert_eq!(decoded, minimal);

        let with_from = HostSendMessageParams {
            to: "*".into(),
            body: "sync".into(),
            from: Some("coordinator".into()),
        };
        let encoded = serde_json::to_value(&with_from).expect("serialize send params with from");
        assert_eq!(encoded.get("from"), Some(&json!("coordinator")));
        let decoded: HostSendMessageParams =
            serde_json::from_value(encoded).expect("deserialize send params with from");
        assert_eq!(decoded, with_from);

        let send_result = HostSendMessageResult {
            delivered_to: vec!["a".into(), "b".into()],
        };
        let send_result_json = serde_json::to_value(&send_result).expect("serialize send result");
        assert_eq!(
            serde_json::from_value::<HostSendMessageResult>(send_result_json)
                .expect("deserialize send result"),
            send_result
        );

        let list_result = HostListPeersResult {
            peers: vec!["lead".into(), "worker".into()],
            sessions: Vec::new(),
        };
        let list_result_json = serde_json::to_value(&list_result).expect("serialize list result");
        assert!(list_result_json.get("sessions").is_none());
        assert_eq!(
            serde_json::from_value::<HostListPeersResult>(list_result_json)
                .expect("deserialize list result"),
            list_result
        );

        let list_with_sessions = HostListPeersResult {
            peers: vec!["lead".into(), "session:abc".into()],
            sessions: vec![PeerSessionInfo {
                peer_id: "session:abc".into(),
                session_id: "abc".into(),
                pid: 4242,
                cwd: PathBuf::from("/workspace/repo"),
                repo_root: Some(PathBuf::from("/workspace/repo")),
                title: Some("Backend".into()),
            }],
        };
        let sessions_json =
            serde_json::to_value(&list_with_sessions).expect("serialize list result with sessions");
        assert_eq!(
            serde_json::from_value::<HostListPeersResult>(sessions_json)
                .expect("deserialize list result with sessions"),
            list_with_sessions
        );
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
    fn plugin_capabilities_background_tasks_round_trip() {
        let empty = PluginCapabilities::default();
        assert!(empty.is_empty());
        assert_eq!(serde_json::to_value(&empty).expect("serialize"), json!({}));
        assert_eq!(
            serde_json::from_value::<PluginCapabilities>(json!({})).expect("deserialize"),
            empty
        );

        let bg_only = PluginCapabilities {
            background_tasks: true,
            ..PluginCapabilities::default()
        };
        assert!(!bg_only.is_empty());
        let encoded = serde_json::to_value(&bg_only).expect("serialize bg_only");
        assert_eq!(encoded, json!({ "background_tasks": true }));
        assert_eq!(
            serde_json::from_value::<PluginCapabilities>(encoded).expect("deserialize bg_only"),
            bg_only
        );
    }

    #[test]
    fn task_started_and_output_round_trip() {
        let started_min = TaskStartedParams {
            task_id: "task-1".into(),
            kind: "bash".into(),
            label: "cargo test".into(),
            description: None,
            output_path: None,
            agent_id: None,
        };
        let started_min_json = serde_json::to_value(&started_min).expect("serialize started_min");
        assert_eq!(
            started_min_json,
            json!({ "task_id": "task-1", "kind": "bash", "label": "cargo test" })
        );
        assert_eq!(
            serde_json::from_value::<TaskStartedParams>(started_min_json)
                .expect("deserialize started_min"),
            started_min
        );

        let started_full = TaskStartedParams {
            task_id: "task-2".into(),
            kind: "bash".into(),
            label: "npm run dev".into(),
            description: Some("Dev server".into()),
            output_path: Some(PathBuf::from("/tmp/task-2.log")),
            agent_id: Some("root".into()),
        };
        let started_full_json =
            serde_json::to_value(&started_full).expect("serialize started_full");
        assert_eq!(
            started_full_json,
            json!({
                "task_id": "task-2",
                "kind": "bash",
                "label": "npm run dev",
                "description": "Dev server",
                "output_path": "/tmp/task-2.log",
                "agent_id": "root",
            })
        );
        assert_eq!(
            serde_json::from_value::<TaskStartedParams>(started_full_json)
                .expect("deserialize started_full"),
            started_full
        );

        for (stream, expected_wire) in [
            (TaskOutputStream::Stdout, "stdout"),
            (TaskOutputStream::Stderr, "stderr"),
        ] {
            let output = TaskOutputParams {
                task_id: "task-1".into(),
                stream,
                chunk: "line\n".into(),
            };
            let encoded = serde_json::to_value(&output).expect("serialize task output");
            assert_eq!(
                encoded,
                json!({
                    "task_id": "task-1",
                    "stream": expected_wire,
                    "chunk": "line\n",
                })
            );
            assert_eq!(
                serde_json::from_value::<TaskOutputParams>(encoded)
                    .expect("deserialize task output"),
                output
            );
        }
    }

    #[test]
    fn task_finished_and_cancel_round_trip() {
        for (state, expected_wire, exit_code, summary) in [
            (TaskFinalState::Completed, "completed", Some(0), None),
            (
                TaskFinalState::Failed,
                "failed",
                Some(1),
                Some("exit status 1".into()),
            ),
            (
                TaskFinalState::Cancelled,
                "cancelled",
                None,
                Some("stopped by user".into()),
            ),
        ] {
            let finished = TaskFinishedParams {
                task_id: "task-1".into(),
                state,
                exit_code,
                summary,
            };
            let encoded = serde_json::to_value(&finished).expect("serialize task finished");
            assert_eq!(encoded["state"], json!(expected_wire));
            assert_eq!(encoded.get("exit_code").is_some(), exit_code.is_some());
            assert_eq!(encoded.get("summary").is_some(), finished.summary.is_some());
            assert_eq!(
                serde_json::from_value::<TaskFinishedParams>(encoded)
                    .expect("deserialize task finished"),
                finished
            );
        }

        let cancel_params = TaskCancelParams {
            task_id: "task-1".into(),
        };
        let cancel_params_json =
            serde_json::to_value(&cancel_params).expect("serialize cancel params");
        assert_eq!(cancel_params_json, json!({ "task_id": "task-1" }));
        assert_eq!(
            serde_json::from_value::<TaskCancelParams>(cancel_params_json)
                .expect("deserialize cancel params"),
            cancel_params
        );

        for cancelled in [true, false] {
            let cancel_result = TaskCancelResult { cancelled };
            let cancel_result_json =
                serde_json::to_value(&cancel_result).expect("serialize cancel result");
            assert_eq!(cancel_result_json, json!({ "cancelled": cancelled }));
            assert_eq!(
                serde_json::from_value::<TaskCancelResult>(cancel_result_json)
                    .expect("deserialize cancel result"),
                cancel_result
            );
        }
    }

    #[test]
    fn service_restart_capability_and_types_round_trip() {
        let caps = PluginCapabilities {
            service_restart: true,
            ..PluginCapabilities::default()
        };
        assert!(!caps.is_empty());
        let encoded_caps = serde_json::to_value(&caps).expect("serialize caps");
        assert_eq!(encoded_caps, json!({ "service_restart": true }));
        assert_eq!(
            serde_json::from_value::<PluginCapabilities>(encoded_caps).expect("deserialize caps"),
            caps
        );

        let params = ServiceRestartParams {
            name: "github".into(),
        };
        let params_json = serde_json::to_value(&params).expect("serialize params");
        assert_eq!(params_json, json!({ "name": "github" }));
        assert_eq!(
            serde_json::from_value::<ServiceRestartParams>(params_json)
                .expect("deserialize params"),
            params
        );

        let minimal = ServiceRestartResult {
            service: PluginServiceStatus {
                name: "github".into(),
                state: PluginServiceState::Ready,
                summary: Some("4 tools".into()),
                error: None,
            },
            manifest: None,
        };
        let minimal_json = serde_json::to_value(&minimal).expect("serialize minimal result");
        assert!(minimal_json.get("manifest").is_none());
        assert_eq!(
            serde_json::from_value::<ServiceRestartResult>(minimal_json)
                .expect("deserialize minimal result"),
            minimal
        );

        let with_manifest = ServiceRestartResult {
            service: minimal.service.clone(),
            manifest: Some(PluginManifest {
                name: "demo".into(),
                version: "0.1.0".into(),
                protocol_version: Some(PROTOCOL_VERSION),
                supported_protocol_versions: Vec::new(),
                capabilities: caps,
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
                services: vec![minimal.service],
            }),
        };
        let full_json = serde_json::to_value(&with_manifest).expect("serialize full result");
        assert!(full_json.get("manifest").is_some());
        assert_eq!(
            serde_json::from_value::<ServiceRestartResult>(full_json)
                .expect("deserialize full result"),
            with_manifest
        );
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
            HostRequest::parse(HOST_METHOD_EMIT_HINT, json!({ "id": "h1", "text": "tip" }),)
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
}
