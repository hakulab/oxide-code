//! Out-of-process command hooks for agent lifecycle events.

mod exec;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::plugin::PluginClient;

use self::exec::{ExecutedHook, execute_hook, executed_hook_from_plugin};

/// Default execution timeout for a command hook (30 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;

/// Lifecycle event at which a command hook executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    /// Fired when an agent session starts.
    SessionStart,
    /// Fired when an agent session ends.
    SessionEnd,
    /// Fired before a user prompt is sent to the model. May block or inject context.
    UserPromptSubmit,
    /// Fired before a tool call executes. May block, modify input, or inject context.
    PreToolUse,
    /// Fired after a tool call finishes executing.
    PostToolUse,
    /// Fired to decide whether a tool call is permitted. May allow, deny, or ask.
    PermissionRequest,
    /// Fired before conversation compaction runs. May inject compaction guidance.
    PreCompact,
    /// Fired when a spawned subagent finishes executing.
    SubagentStop,
    /// Fired after each model turn completes.
    TurnEnd,
    /// Fired when the agent loop finishes.
    Stop,
}

/// Decision returned by a permission hook or fallback permission handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Allow the tool call to proceed without prompting.
    Allow,
    /// Deny and block the tool call.
    Deny,
    /// Defer to user approval or the fallback permission handler.
    Ask,
}

/// Outcome of evaluating the [`HookEvent::PermissionRequest`] hook chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionHookOutcome {
    /// Decision rendered by the first decisive hook.
    pub decision: PermissionDecision,
    /// Optional human-readable reason for the decision.
    pub reason: Option<String>,
}

/// Policy controlling how hook execution errors are handled on blocking-capable events.
///
/// Honored on [`HookEvent::PreToolUse`], [`HookEvent::UserPromptSubmit`], and
/// [`HookEvent::PermissionRequest`]. Other events report [`HookOutcome::Error`] and continue.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorPolicy {
    /// Fail open and allow the operation to proceed (default).
    #[default]
    Allow,
    /// Fail closed and block the operation as if the hook exited with code `2`.
    Block,
}

/// Configuration for a single out-of-process command hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional tool name filter (exact name or `*` glob, such as `mcp__*`) for tool events.
    pub matcher: Option<String>,
    /// Executable and arguments invoked when the hook fires.
    pub command: Vec<String>,
    /// Optional execution timeout in milliseconds (defaults to [`DEFAULT_HOOK_TIMEOUT_MS`]).
    pub timeout_ms: Option<u64>,
    /// Error handling policy for blocking-capable events (defaults to [`HookErrorPolicy::Allow`]).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
}

impl HookConfig {
    /// Returns `true` when this hook applies to `event` and optional `tool_name`.
    pub fn matches(&self, event: HookEvent, tool_name: Option<&str>) -> bool {
        self.event == event && matches_tool_matcher(self.matcher.as_deref(), tool_name)
    }

    /// Returns the effective timeout duration for this hook.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS))
    }
}

pub(crate) fn matches_tool_matcher(matcher: Option<&str>, tool_name: Option<&str>) -> bool {
    match (matcher, tool_name) {
        (None | Some("*"), _) => true,
        (Some(pattern), Some(name)) => glob_matches(pattern, name),
        (Some(_), None) => false,
    }
}

pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat_bytes = pattern.as_bytes();
    let text_bytes = text.as_bytes();
    let (mut p_idx, mut t_idx) = (0, 0);
    let mut star_pattern_idx: Option<usize> = None;
    let mut star_match_end = 0;

    while t_idx < text_bytes.len() {
        if p_idx < pat_bytes.len() && pat_bytes[p_idx] == text_bytes[t_idx] {
            p_idx += 1;
            t_idx += 1;
        } else if p_idx < pat_bytes.len() && pat_bytes[p_idx] == b'*' {
            star_pattern_idx = Some(p_idx);
            p_idx += 1;
            star_match_end = t_idx;
        } else if let Some(star_idx) = star_pattern_idx {
            p_idx = star_idx + 1;
            star_match_end += 1;
            t_idx = star_match_end;
        } else {
            return false;
        }
    }

    while p_idx < pat_bytes.len() && pat_bytes[p_idx] == b'*' {
        p_idx += 1;
    }

    p_idx == pat_bytes.len()
}

/// Structured JSON payload delivered to a hook process on stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookInput {
    /// Lifecycle event name.
    pub event: HookEvent,
    /// Working directory for the current agent session.
    pub cwd: PathBuf,
    /// User prompt text, when firing [`HookEvent::UserPromptSubmit`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// 1-based turn counter, when firing [`HookEvent::TurnEnd`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    /// Tool name, when the event is tool-related.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Tool input arguments, when the event is tool-related.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<Value>,
    /// Tool output content, when firing [`HookEvent::PostToolUse`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<String>,
    /// Whether the tool execution reported an error, when firing [`HookEvent::PostToolUse`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_is_error: Option<bool>,
    /// Optional reason or context attached to [`HookEvent::PermissionRequest`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Active session identifier, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Compaction trigger (`"manual"` or `"auto"`), when firing [`HookEvent::PreCompact`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// Optional user-supplied focus instructions, when firing [`HookEvent::PreCompact`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
}

impl HookInput {
    /// Constructs a [`HookEvent::SessionStart`] payload.
    pub fn session_start(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::SessionStart, cwd)
    }

    /// Constructs a [`HookEvent::SessionEnd`] payload.
    pub fn session_end(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::SessionEnd, cwd)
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

    fn bare(event: HookEvent, cwd: impl Into<PathBuf>) -> Self {
        Self {
            event,
            cwd: cwd.into(),
            prompt: None,
            turn: None,
            tool_name: None,
            tool_input: None,
            tool_output: None,
            tool_is_error: None,
            reason: None,
            session_id: None,
            trigger: None,
            custom_instructions: None,
        }
    }
}

/// Optional structured output parsed from a hook's stdout JSON on exit code `0`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSpecificOutput {
    /// Optional replacement tool input JSON (honored on [`HookEvent::PreToolUse`]).
    pub updated_input: Option<Value>,
    /// Optional additional context or system message from the hook.
    pub additional_context: Option<String>,
    /// Optional permission decision (honored on [`HookEvent::PermissionRequest`]).
    pub permission_decision: Option<PermissionDecision>,
    /// Optional human-readable reason for [`Self::permission_decision`].
    pub permission_decision_reason: Option<String>,
}

/// Error produced while executing a command hook.
#[derive(Debug, Error)]
pub enum HookError {
    /// Hook command vector was empty.
    #[error("hook command must contain at least an executable name")]
    EmptyCommand,
    /// Failed to serialize hook input payload.
    #[error("failed to serialize hook input: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Failed to spawn hook process.
    #[error("failed to spawn hook `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed while writing stdin or reading output from hook process.
    #[error("I/O error communicating with hook `{program}`: {source}")]
    Io {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Hook process exceeded its configured timeout.
    #[error("hook `{program}` timed out after {timeout_ms}ms")]
    Timeout {
        /// Executable name.
        program: String,
        /// Timeout duration in milliseconds.
        timeout_ms: u64,
    },
    /// Hook process exited with a non-zero status other than `2`.
    #[error("hook `{program}` exited with status {status}: {message}")]
    ExitStatus {
        /// Executable name.
        program: String,
        /// Exit status string.
        status: String,
        /// Trimmed stderr or stdout message.
        message: String,
    },
}

/// Outcome of running one or more hooks for an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    /// Hook(s) allowed the operation to proceed.
    Allow {
        /// Optional system message or additional context returned by a hook.
        system_message: Option<String>,
        /// Optional updated tool input returned by a [`HookEvent::PreToolUse`] hook.
        updated_input: Option<Value>,
    },
    /// A hook blocked the operation (exit code `2`) with a reason fed back to the model.
    Block {
        /// Human-readable reason for blocking.
        reason: String,
    },
    /// A hook failed to execute or exited with an unexpected non-zero status.
    Error {
        /// Human-readable error description.
        message: String,
    },
}

/// Executes configured command hooks and plugin-subscribed hooks for agent lifecycle events.
#[derive(Debug, Default, Clone)]
pub struct HookRunner {
    hooks: Vec<HookConfig>,
    plugins: Vec<Arc<PluginClient>>,
}

impl HookRunner {
    /// Creates a new [`HookRunner`] with the given command hook definitions.
    pub fn new(hooks: Vec<HookConfig>) -> Self {
        Self {
            hooks,
            plugins: Vec::new(),
        }
    }

    /// Attaches plugin clients whose manifest hook subscriptions will run after command hooks.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
        self.plugins = plugins;
        self
    }

    /// Appends a single plugin client to this runner.
    pub fn add_plugin(&mut self, plugin: Arc<PluginClient>) {
        self.plugins.push(plugin);
    }

    /// Returns `true` when neither command hooks nor plugin hook subscriptions are configured.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
            && self
                .plugins
                .iter()
                .all(|plugin| plugin.manifest().hooks.is_empty())
    }

    /// Runs all hooks matching `input` in order (command hooks first, then plugin hooks).
    ///
    /// Short-circuits on the first [`HookOutcome::Block`] or [`HookOutcome::Error`]. When a
    /// [`HookEvent::PreToolUse`] hook returns `updated_input`, subsequent matching hooks receive
    /// the updated input.
    pub async fn run(&self, input: &HookInput) -> HookOutcome {
        let mut acc = HookAccumulator::new(input);

        for hook in &self.hooks {
            if !hook.matches(acc.input.event, acc.input.tool_name.as_deref()) {
                continue;
            }

            let executed = execute_hook(hook, &acc.input)
                .await
                .map_err(|err| err.to_string());
            if let Some(short_circuit) = acc.apply(executed, hook.on_error) {
                return short_circuit;
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if !sub.matches(acc.input.event, acc.input.tool_name.as_deref()) {
                    continue;
                }

                let executed = plugin
                    .invoke_hook(&acc.input)
                    .await
                    .map(executed_hook_from_plugin)
                    .map_err(|err| err.to_string());
                if let Some(short_circuit) = acc.apply(executed, sub.on_error) {
                    return short_circuit;
                }
            }
        }

        acc.into_allow()
    }

    /// Evaluates matching [`HookEvent::PermissionRequest`] hooks in order (command hooks first,
    /// then plugin hooks).
    ///
    /// Returns the first decisive [`PermissionHookOutcome`]:
    /// - Exit `2`, plugin `block: true`, or `permissionDecision: "deny"` yields
    ///   [`PermissionDecision::Deny`].
    /// - `permissionDecision: "allow"` yields [`PermissionDecision::Allow`].
    /// - `permissionDecision: "ask"` yields [`PermissionDecision::Ask`].
    /// - Exit `0` or plugin allow with no `permissionDecision` has no opinion and falls through to
    ///   the next hook.
    /// - Execution errors yield [`PermissionDecision::Deny`] when `on_error = "block"`, otherwise
    ///   fall through.
    ///
    /// Returns `None` when no matching hook renders a decision.
    pub async fn evaluate_permission(&self, input: &HookInput) -> Option<PermissionHookOutcome> {
        for hook in &self.hooks {
            if !hook.matches(input.event, input.tool_name.as_deref()) {
                continue;
            }

            if let Some(decision) = extract_permission_outcome(
                execute_hook(hook, input)
                    .await
                    .map_err(|err| err.to_string()),
                hook.on_error,
            ) {
                return Some(decision);
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if !sub.matches(input.event, input.tool_name.as_deref()) {
                    continue;
                }

                let executed = plugin
                    .invoke_hook(input)
                    .await
                    .map(executed_hook_from_plugin)
                    .map_err(|err| err.to_string());
                if let Some(decision) = extract_permission_outcome(executed, sub.on_error) {
                    return Some(decision);
                }
            }
        }

        None
    }
}

struct HookAccumulator {
    input: HookInput,
    system_message: Option<String>,
    updated_input: Option<Value>,
}

impl HookAccumulator {
    fn new(input: &HookInput) -> Self {
        Self {
            input: input.clone(),
            system_message: None,
            updated_input: None,
        }
    }

    fn apply(
        &mut self,
        executed: Result<ExecutedHook, String>,
        on_error: HookErrorPolicy,
    ) -> Option<HookOutcome> {
        match executed {
            Ok(ExecutedHook {
                outcome:
                    HookOutcome::Allow {
                        system_message,
                        updated_input,
                    },
                ..
            }) => {
                if self.input.event == HookEvent::PreToolUse
                    && let Some(updated) = updated_input
                {
                    self.input.tool_input = Some(updated.clone());
                    self.updated_input = Some(updated);
                }

                if let Some(msg) = system_message {
                    match &mut self.system_message {
                        Some(existing) => {
                            existing.push('\n');
                            existing.push_str(&msg);
                        }

                        None => self.system_message = Some(msg),
                    }
                }

                None
            }

            Ok(ExecutedHook {
                outcome: outcome @ (HookOutcome::Block { .. } | HookOutcome::Error { .. }),
                ..
            }) => Some(outcome),

            Err(message) => {
                if on_error == HookErrorPolicy::Block
                    && matches!(
                        self.input.event,
                        HookEvent::PreToolUse
                            | HookEvent::UserPromptSubmit
                            | HookEvent::PermissionRequest
                    )
                {
                    Some(HookOutcome::Block { reason: message })
                } else {
                    Some(HookOutcome::Error { message })
                }
            }
        }
    }

    fn into_allow(self) -> HookOutcome {
        HookOutcome::Allow {
            system_message: self.system_message,
            updated_input: self.updated_input,
        }
    }
}

fn extract_permission_outcome(
    executed: Result<ExecutedHook, String>,
    on_error: HookErrorPolicy,
) -> Option<PermissionHookOutcome> {
    match executed {
        Ok(ExecutedHook {
            outcome: HookOutcome::Block { reason },
            ..
        }) => Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            reason: Some(reason),
        }),

        Ok(ExecutedHook {
            permission: Some(decision),
            ..
        }) => Some(decision),

        Ok(ExecutedHook { .. }) => None,

        Err(message) => {
            if on_error == HookErrorPolicy::Block {
                Some(PermissionHookOutcome {
                    decision: PermissionDecision::Deny,
                    reason: Some(message),
                })
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
