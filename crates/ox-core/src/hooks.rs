//! Out-of-process command hooks for agent lifecycle events.

mod exec;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use globset::Glob;
use ox_protocol::plugin::PluginHookSubscription;
pub use ox_protocol::plugin::{
    HookErrorPolicy, HookEvent, HookSpecificOutput, PermissionDecision, PromptWaitKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use self::exec::{ExecutedHook, execute_hook, executed_hook_from_plugin};
use crate::plugin::PluginClient;

/// Maximum number of characters logged for a command hook's `source`.
const MAX_LOG_SOURCE_CHARS: usize = 256;

/// Default execution timeout for a command hook (30 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;

/// Outcome of evaluating the [`HookEvent::PermissionRequest`] hook chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionHookOutcome {
    /// Decision rendered by the first decisive hook.
    pub decision: PermissionDecision,
    /// Optional human-readable reason for the decision.
    pub reason: Option<String>,
}

/// Configuration for a single out-of-process command hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional tool name filters (exact names or `globset` globs, such as `["write", "edit"]`).
    /// Empty or containing `"*"` matches all invocations of [`Self::event`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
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
        self.event == event && matches_tool_matchers(&self.matchers, tool_name)
    }

    /// Returns the effective timeout duration for this hook.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS))
    }
}

/// Structured JSON payload delivered to a hook process on stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookInput {
    /// Lifecycle event name.
    pub event: HookEvent,
    /// Working directory for the current agent session.
    pub cwd: PathBuf,
    /// Active session identifier, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// User prompt text, when firing [`HookEvent::UserPromptSubmit`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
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

    /// Attaches an active session identifier to this hook payload.
    #[must_use]
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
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
    pub fn with_stop_block_count(mut self, count: usize) -> Self {
        self.stop_block_count = Some(count);
        self
    }

    fn bare(event: HookEvent, cwd: impl Into<PathBuf>) -> Self {
        Self {
            event,
            cwd: cwd.into(),
            session_id: None,
            prompt: None,
            tool_name: None,
            tool_input: None,
            tool_output: None,
            tool_is_error: None,
            reason: None,
            trigger: None,
            custom_instructions: None,
            turn: None,
            last_assistant_message: None,
            stop_block_count: None,
            wait_kind: None,
        }
    }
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
        /// Numeric exit code when the process terminated normally.
        exit_code: Option<i32>,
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

    /// Returns a cloned runner excluding any plugin whose manifest name matches `plugin_name`.
    #[must_use]
    pub fn without_plugin(&self, plugin_name: &str) -> Self {
        let plugins = self
            .plugins
            .iter()
            .filter(|plugin| plugin.manifest().name != plugin_name)
            .cloned()
            .collect();
        Self {
            hooks: self.hooks.clone(),
            plugins,
        }
    }

    /// Returns `true` when neither command hooks nor plugin hook subscriptions are configured.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
            && self
                .plugins
                .iter()
                .all(|plugin| plugin.manifest().hooks.is_empty())
    }

    /// Returns `true` when at least one command hook or plugin subscription handles `event`.
    pub fn has_hooks_for(&self, event: HookEvent) -> bool {
        self.hooks.iter().any(|hook| hook.event == event)
            || self
                .plugins
                .iter()
                .any(|plugin| plugin.manifest().hooks.iter().any(|sub| sub.event == event))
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

            let started = Instant::now();
            let raw = execute_hook(hook, &acc.input).await;
            let duration_ms = elapsed_millis(started);
            let exit_code = log_exit_code(&raw);
            let executed = raw.map_err(|err| err.to_string());
            let (decision, intervened, error) =
                run_log_outcome(acc.input.event, &executed, hook.on_error);
            log_hook_execution(
                &acc.input,
                &HookLogMeta {
                    matchers: &hook.matchers,
                    source_kind: "command",
                    source: format_command_source(&hook.command),
                    exit_code,
                    error,
                    duration_ms,
                    on_error: hook.on_error,
                    decision,
                    intervened,
                },
            );

            if let Some(short_circuit) = acc.apply(executed, hook.on_error) {
                return short_circuit;
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if !subscription_matches(sub, acc.input.event, acc.input.tool_name.as_deref()) {
                    continue;
                }

                let started = Instant::now();
                let executed = plugin
                    .invoke_hook(&acc.input)
                    .await
                    .map(executed_hook_from_plugin)
                    .map_err(|err| err.to_string());
                let duration_ms = elapsed_millis(started);
                let (decision, intervened, error) =
                    run_log_outcome(acc.input.event, &executed, sub.on_error);
                log_hook_execution(
                    &acc.input,
                    &HookLogMeta {
                        matchers: &sub.matchers,
                        source_kind: "plugin",
                        source: plugin.manifest().name.clone(),
                        exit_code: None,
                        error,
                        duration_ms,
                        on_error: sub.on_error,
                        decision,
                        intervened,
                    },
                );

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

            let started = Instant::now();
            let raw = execute_hook(hook, input).await;
            let duration_ms = elapsed_millis(started);
            let exit_code = log_exit_code(&raw);
            let executed = raw.map_err(|err| err.to_string());
            let error = executed.as_ref().err().cloned();
            let outcome = extract_permission_outcome(executed, hook.on_error);
            let decision = permission_log_decision(outcome.as_ref(), error.is_some());
            let intervened = matches!(
                outcome,
                Some(PermissionHookOutcome {
                    decision: PermissionDecision::Deny,
                    ..
                })
            );
            log_hook_execution(
                input,
                &HookLogMeta {
                    matchers: &hook.matchers,
                    source_kind: "command",
                    source: format_command_source(&hook.command),
                    exit_code,
                    error,
                    duration_ms,
                    on_error: hook.on_error,
                    decision,
                    intervened,
                },
            );

            if let Some(decision) = outcome {
                return Some(decision);
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if !subscription_matches(sub, input.event, input.tool_name.as_deref()) {
                    continue;
                }

                let started = Instant::now();
                let executed = plugin
                    .invoke_hook(input)
                    .await
                    .map(executed_hook_from_plugin)
                    .map_err(|err| err.to_string());
                let duration_ms = elapsed_millis(started);
                let error = executed.as_ref().err().cloned();
                let outcome = extract_permission_outcome(executed, sub.on_error);
                let decision = permission_log_decision(outcome.as_ref(), error.is_some());
                let intervened = matches!(
                    outcome,
                    Some(PermissionHookOutcome {
                        decision: PermissionDecision::Deny,
                        ..
                    })
                );
                log_hook_execution(
                    input,
                    &HookLogMeta {
                        matchers: &sub.matchers,
                        source_kind: "plugin",
                        source: plugin.manifest().name.clone(),
                        exit_code: None,
                        error,
                        duration_ms,
                        on_error: sub.on_error,
                        decision,
                        intervened,
                    },
                );

                if let Some(decision) = outcome {
                    return Some(decision);
                }
            }
        }

        None
    }
}

struct HookLogMeta<'a> {
    matchers: &'a [String],
    source_kind: &'static str,
    source: String,
    exit_code: Option<i32>,
    error: Option<String>,
    duration_ms: i64,
    on_error: HookErrorPolicy,
    decision: &'static str,
    intervened: bool,
}

fn log_hook_execution(input: &HookInput, meta: &HookLogMeta<'_>) {
    let event = hook_event_name(input.event);
    let tool = input.tool_name.as_deref();
    let matcher = join_matchers(meta.matchers);
    let matcher = matcher.as_deref();
    let on_error = hook_error_policy_name(meta.on_error);
    let error = meta.error.as_deref();

    if error.is_some() {
        tracing::warn!(
            event,
            tool,
            matcher,
            source_kind = meta.source_kind,
            source = %meta.source,
            decision = meta.decision,
            duration_ms = meta.duration_ms,
            exit_code = meta.exit_code,
            error,
            on_error,
            "hook execution failed"
        );
    } else if meta.intervened {
        tracing::info!(
            event,
            tool,
            matcher,
            source_kind = meta.source_kind,
            source = %meta.source,
            decision = meta.decision,
            duration_ms = meta.duration_ms,
            exit_code = meta.exit_code,
            error,
            on_error,
            "hook intervened"
        );
    } else {
        tracing::debug!(
            event,
            tool,
            matcher,
            source_kind = meta.source_kind,
            source = %meta.source,
            decision = meta.decision,
            duration_ms = meta.duration_ms,
            exit_code = meta.exit_code,
            error,
            on_error,
            "hook completed"
        );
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
                if on_error == HookErrorPolicy::Block && is_blocking_event(self.input.event) {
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

/// Returns `true` when `sub` applies to `event` and optional `tool_name`.
pub(crate) fn subscription_matches(
    sub: &PluginHookSubscription,
    event: HookEvent,
    tool_name: Option<&str>,
) -> bool {
    sub.event == event && matches_tool_matchers(&sub.matchers, tool_name)
}

/// Matches a list of glob `matchers` patterns against an optional `tool_name`.
pub(crate) fn matches_tool_matchers(matchers: &[String], tool_name: Option<&str>) -> bool {
    if matchers.is_empty() || matchers.iter().any(|pattern| pattern == "*") {
        return true;
    }
    let Some(name) = tool_name else {
        return false;
    };
    matchers.iter().any(|pattern| glob_matches(pattern, name))
}

/// Matches `text` against a glob `pattern` (`*`, `**`, `?`, `{a,b}`).
pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    Glob::new(pattern).is_ok_and(|glob| glob.compile_matcher().is_match(text))
}

/// Validates that `pattern` compiles as a `globset` matcher pattern.
pub fn validate_glob(pattern: &str) -> Result<(), String> {
    Glob::new(pattern)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn elapsed_millis(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

fn log_exit_code(raw: &Result<ExecutedHook, HookError>) -> Option<i32> {
    match raw {
        Ok(executed) => executed.exit_code,
        Err(HookError::ExitStatus { exit_code, .. }) => *exit_code,
        Err(_) => None,
    }
}

fn run_log_outcome(
    event: HookEvent,
    executed: &Result<ExecutedHook, String>,
    on_error: HookErrorPolicy,
) -> (&'static str, bool, Option<String>) {
    match executed {
        Ok(ExecutedHook {
            outcome: HookOutcome::Allow { updated_input, .. },
            ..
        }) => {
            let modified_input = event == HookEvent::PreToolUse && updated_input.is_some();
            ("allow", modified_input, None)
        }
        Ok(ExecutedHook {
            outcome: HookOutcome::Block { .. },
            ..
        }) => ("block", true, None),
        Ok(ExecutedHook {
            outcome: HookOutcome::Error { message },
            ..
        }) => ("error", false, Some(message.clone())),
        Err(message) => {
            let decision = if on_error == HookErrorPolicy::Block && is_blocking_event(event) {
                "block"
            } else {
                "error"
            };
            (decision, false, Some(message.clone()))
        }
    }
}

const fn is_blocking_event(event: HookEvent) -> bool {
    matches!(
        event,
        HookEvent::UserPromptSubmit
            | HookEvent::PreToolUse
            | HookEvent::PermissionRequest
            | HookEvent::Stop
    )
}

fn permission_log_decision(
    outcome: Option<&PermissionHookOutcome>,
    had_error: bool,
) -> &'static str {
    match outcome {
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Allow,
            ..
        }) => "allow",
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            ..
        }) => "deny",
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Ask,
            ..
        }) => "ask",
        None if had_error => "error",
        None => "none",
    }
}

fn hook_event_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::SessionStart => "SessionStart",
        HookEvent::UserPromptSubmit => "UserPromptSubmit",
        HookEvent::PreToolUse => "PreToolUse",
        HookEvent::PermissionRequest => "PermissionRequest",
        HookEvent::PostToolUse => "PostToolUse",
        HookEvent::PreCompact => "PreCompact",
        HookEvent::SubagentStop => "SubagentStop",
        HookEvent::TurnEnd => "TurnEnd",
        HookEvent::Stop => "Stop",
        HookEvent::PromptWait => "PromptWait",
        HookEvent::SessionEnd => "SessionEnd",
    }
}

fn hook_error_policy_name(policy: HookErrorPolicy) -> &'static str {
    match policy {
        HookErrorPolicy::Allow => "allow",
        HookErrorPolicy::Block => "block",
    }
}

fn join_matchers(matchers: &[String]) -> Option<String> {
    (!matchers.is_empty()).then(|| matchers.join(","))
}

fn format_command_source(command: &[String]) -> String {
    let joined = command.join(" ");
    let mut chars = joined.chars();
    let truncated: String = chars.by_ref().take(MAX_LOG_SOURCE_CHARS).collect();
    if chars.next().is_some() {
        truncated
    } else {
        joined
    }
}

#[cfg(test)]
mod tests;
