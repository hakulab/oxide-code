//! Lifecycle hook events, payloads, subscriptions, and results for the plugin protocol.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(doc)]
use super::PluginManifest;
use super::{PermissionDecision, PromptWaitKind, SessionMode, WireMessage};

/// Standard [`HookInput::reason`] value attached to [`HookEvent::SessionEnd`] on explicit session
/// closure.
pub const SESSION_END_REASON_CLOSE: &str = "close";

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

/// Evaluation stage for [`HookEvent::PermissionRequest`] plugin subscriptions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionHookStage {
    /// Deterministic policy hooks evaluated before the session permission cache (default).
    #[default]
    Policy,
    /// Classifier hooks evaluated after a session permission cache miss.
    Classifier,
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
    /// Context tags introduced into the session by this hook output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tags: Vec<String>,
    /// Optional verbatim block preserved verbatim after compaction (honored on
    /// [`HookEvent::PreCompact`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserved_context: Option<String>,
    /// Context tags represented by [`Self::preserved_context`] (honored on
    /// [`HookEvent::PreCompact`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_context_tags: Vec<String>,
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
    /// User prompt text, when firing [`HookEvent::UserPromptSubmit`] or [`HookEvent::Stop`].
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
    /// Optional reason or context attached to [`HookEvent::PermissionRequest`],
    /// [`HookEvent::PromptWait`], or [`HookEvent::SessionEnd`] (for example,
    /// [`SESSION_END_REASON_CLOSE`] on explicit session closure).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Active evaluation stage when firing [`HookEvent::PermissionRequest`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_stage: Option<PermissionHookStage>,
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
    /// Whether the event fired inside a spawned subagent or teammate, when firing
    /// [`HookEvent::TurnEnd`] or [`HookEvent::SessionEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_subagent: Option<bool>,
    /// Active agent profile name for the turn, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    /// Bounded recent conversation messages, when firing [`HookEvent::Stop`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_messages: Vec<WireMessage>,
    /// Context tags already active in the current session, when firing
    /// [`HookEvent::UserPromptSubmit`], [`HookEvent::PostToolUse`], or [`HookEvent::PreCompact`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_context_tags: Vec<String>,
    /// Pinned context identifiers configured for the session, when firing
    /// [`HookEvent::PreCompact`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_context: Vec<String>,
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
    ///
    /// Hosts attach `with_reason(Some(SESSION_END_REASON_CLOSE.to_owned()))` on explicit session
    /// closure and `with_is_subagent(true)` when firing from a spawned subagent or teammate.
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

    /// Attaches user prompt text to this hook payload.
    #[must_use]
    pub fn with_prompt(mut self, prompt: Option<String>) -> Self {
        self.prompt = prompt;
        self
    }

    /// Attaches an optional reason or context string (such as [`SESSION_END_REASON_CLOSE`] on
    /// [`HookEvent::SessionEnd`]) to this hook payload.
    #[must_use]
    pub fn with_reason(mut self, reason: Option<String>) -> Self {
        self.reason = reason;
        self
    }

    /// Attaches the active [`PermissionHookStage`] to this hook payload.
    #[must_use]
    pub const fn with_permission_stage(mut self, stage: PermissionHookStage) -> Self {
        self.permission_stage = Some(stage);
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

    /// Attaches whether the event fired inside a subagent or teammate to this hook payload.
    #[must_use]
    pub const fn with_is_subagent(mut self, is_subagent: bool) -> Self {
        self.is_subagent = Some(is_subagent);
        self
    }

    /// Attaches the active agent profile name to this hook payload.
    #[must_use]
    pub fn with_agent_profile(mut self, agent_profile: Option<String>) -> Self {
        self.agent_profile = agent_profile;
        self
    }

    /// Attaches a bounded window of recent conversation messages to this hook payload.
    #[must_use]
    pub fn with_recent_messages(mut self, messages: Vec<WireMessage>) -> Self {
        self.recent_messages = messages;
        self
    }

    /// Attaches context tags currently active in the session to this hook payload.
    #[must_use]
    pub fn with_active_context_tags(mut self, tags: Vec<String>) -> Self {
        self.active_context_tags = tags;
        self
    }

    /// Attaches pinned context identifiers configured for the session to this hook payload.
    #[must_use]
    pub fn with_pinned_context(mut self, pinned: Vec<String>) -> Self {
        self.pinned_context = pinned;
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
            permission_stage: None,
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
            is_subagent: None,
            agent_profile: None,
            recent_messages: Vec::new(),
            active_context_tags: Vec::new(),
            pinned_context: Vec::new(),
        }
    }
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
    /// Optional evaluation stage for [`HookEvent::PermissionRequest`] subscriptions
    /// (defaults to [`PermissionHookStage::Policy`] when omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<PermissionHookStage>,
}

impl PluginHookSubscription {
    /// Returns the effective [`PermissionHookStage`] for this subscription
    /// (defaults to [`PermissionHookStage::Policy`] when [`Self::stage`] is `None`).
    #[must_use]
    pub const fn effective_stage(&self) -> PermissionHookStage {
        match self.stage {
            Some(stage) => stage,
            None => PermissionHookStage::Policy,
        }
    }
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
