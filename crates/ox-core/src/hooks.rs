//! Out-of-process command hooks for agent lifecycle events.

mod exec;

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use globset::Glob;
use ox_protocol::plugin::PluginHookSubscription;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use self::exec::{ExecutedHook, ExecutedOutcome, execute_hook, executed_hook_from_plugin};
use crate::budget::truncate_chars_with_marker;
use crate::plugin::{PluginClient, PluginError};

pub use ox_protocol::plugin::{
    HookErrorPolicy, HookEvent, HookInput, HookSpecificOutput, HookUsage, PermissionDecision,
    PermissionHookStage, PromptWaitKind, SESSION_END_REASON_CLOSE,
};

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
    /// Optional matcher filters (exact names or `globset` globs, such as `["write", "edit"]`).
    /// Matches `tool_name` on tool events and `wait_kind` on [`HookEvent::PromptWait`].
    /// Empty or containing `"*"` matches all invocations of [`Self::event`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
    /// Executable and arguments invoked when the hook fires.
    ///
    /// Deserializes from either an argv array (`["cmd", "arg"]`) or a single executable string
    /// (`"/path/to/hook"`), normalized to a one-element `Vec<String>`.
    #[serde(deserialize_with = "deserialize_command")]
    pub command: Vec<String>,
    /// Optional execution timeout in milliseconds (defaults to [`DEFAULT_HOOK_TIMEOUT_MS`]).
    pub timeout_ms: Option<u64>,
    /// Error handling policy for blocking-capable events (defaults to [`HookErrorPolicy::Allow`]).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
}

impl HookConfig {
    /// Returns `true` when this hook applies to `event` and optional matcher `target`
    /// (`tool_name` on tool events, or `wait_kind` on [`HookEvent::PromptWait`]).
    pub fn matches(&self, event: HookEvent, target: Option<&str>) -> bool {
        self.event == event && matches_tool_matchers(&self.matchers, target)
    }

    /// Returns `true` when this hook applies to `input`.
    pub fn matches_input(&self, input: &HookInput) -> bool {
        self.matches(input.event, matcher_target(input))
    }

    /// Returns the effective timeout duration for this hook.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CommandRepr {
    List(Vec<String>),
    Single(String),
}

fn deserialize_command<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match CommandRepr::deserialize(deserializer)? {
        CommandRepr::List(argv) => Ok(argv),
        CommandRepr::Single(program) => Ok(vec![program]),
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
    /// Hook execution was cancelled before completion.
    #[error("hook `{program}` cancelled")]
    Cancelled {
        /// Executable name.
        program: String,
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
        /// Context tags introduced into the session by allowing hook(s).
        context_tags: Vec<String>,
        /// Optional preserved context block returned by [`HookEvent::PreCompact`] hook(s).
        preserved_context: Option<String>,
        /// Context tags represented by [`Self::Allow::preserved_context`].
        preserved_context_tags: Vec<String>,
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

    /// Returns the configured command hooks in declaration order.
    #[must_use]
    pub fn command_hooks(&self) -> &[HookConfig] {
        &self.hooks
    }

    /// Returns the attached plugin clients whose manifests may subscribe to hooks.
    #[must_use]
    pub fn plugin_clients(&self) -> &[Arc<PluginClient>] {
        &self.plugins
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

    /// Returns `true` when at least one command hook or plugin subscription handles
    /// [`HookEvent::PermissionRequest`] in `stage`.
    ///
    /// Command hooks always run in [`PermissionHookStage::Policy`].
    #[must_use]
    pub fn has_permission_hooks_for_stage(&self, stage: PermissionHookStage) -> bool {
        let has_command_hook = stage != PermissionHookStage::Classifier
            && self
                .hooks
                .iter()
                .any(|hook| hook.event == HookEvent::PermissionRequest);
        has_command_hook
            || self.plugins.iter().any(|plugin| {
                plugin.manifest().hooks.iter().any(|sub| {
                    sub.event == HookEvent::PermissionRequest && sub.effective_stage() == stage
                })
            })
    }

    /// Returns `true` when any active plugin advertises `PluginCapabilities::permission_classifier`
    /// or any command hook subscribes to [`HookEvent::PermissionRequest`].
    #[must_use]
    pub fn has_permission_classifier(&self) -> bool {
        self.hooks
            .iter()
            .any(|hook| hook.event == HookEvent::PermissionRequest)
            || self
                .plugins
                .iter()
                .any(|plugin| Self::is_classifier(plugin))
    }

    fn is_classifier(plugin: &PluginClient) -> bool {
        !plugin.is_unavailable() && plugin.manifest().capabilities.permission_classifier
    }

    /// Runs all hooks matching `input` in order (command hooks first, then plugin hooks).
    ///
    /// Short-circuits on the first [`HookOutcome::Block`]. Failing hooks with
    /// [`HookErrorPolicy::Allow`] (or on non-blocking events) are logged and do not prevent
    /// remaining command or plugin hooks from running. When a [`HookEvent::PreToolUse`] hook
    /// returns `updated_input`, subsequent matching hooks receive the updated input.
    pub async fn run(&self, input: &HookInput) -> HookOutcome {
        self.run_cancellable(input, None).await
    }

    /// Runs all hooks matching `input` in order while observing `cancel`.
    ///
    /// When `cancel` fires, terminates any in-flight command-hook process group, sends
    /// `$/cancelRequest` to any in-flight plugin hook, and aborts remaining hooks cleanly without
    /// logging a warning.
    pub async fn run_cancellable(
        &self,
        input: &HookInput,
        cancel: Option<&CancellationToken>,
    ) -> HookOutcome {
        let mut acc = HookAccumulator::default();
        if let Some(short_circuit) = self
            .dispatch_matching_hooks(
                Cow::Borrowed(input),
                None,
                cancel,
                |current_input, executed, on_error, _| {
                    let (decision, intervened, error) =
                        run_log_outcome(current_input.event, &executed, on_error);
                    let short_circuit = acc.apply(current_input, executed, on_error);
                    HookDispatchOutcome {
                        decision,
                        intervened,
                        error,
                        short_circuit,
                    }
                },
            )
            .await
        {
            return short_circuit;
        }
        acc.into_outcome()
    }

    /// Evaluates matching [`HookEvent::PermissionRequest`] hooks with optional stage filtering and
    /// cancellation.
    ///
    /// When `stage` is `Some`, command hooks run only when `stage != Some(Classifier)` and plugin
    /// subscriptions are filtered to those whose [`PluginHookSubscription::effective_stage`]
    /// matches `stage`. The flag records whether a classifier ran, even if it returned no
    /// decision. When `cancel` fires, terminates any active command-hook process group, sends
    /// `$/cancelRequest` to any active plugin hook, and aborts cleanly without a warning.
    pub(crate) async fn evaluate_permission(
        &self,
        input: &HookInput,
        stage: Option<PermissionHookStage>,
        cancel: Option<&CancellationToken>,
    ) -> (Option<PermissionHookOutcome>, bool) {
        let mut matched = false;
        let outcome = self
            .dispatch_matching_hooks(
                Cow::Borrowed(input),
                stage,
                cancel,
                |_, executed, on_error, plugin| {
                    matched |= plugin.is_none_or(Self::is_classifier);
                    let error = executed.as_ref().err().cloned();
                    let short_circuit = extract_permission_outcome(executed, on_error);
                    let (decision, intervened) =
                        permission_log_outcome(short_circuit.as_ref(), error.is_some());
                    HookDispatchOutcome {
                        decision,
                        intervened,
                        error,
                        short_circuit,
                    }
                },
            )
            .await;
        (outcome, matched)
    }

    async fn dispatch_matching_hooks<T>(
        &self,
        mut input: Cow<'_, HookInput>,
        stage: Option<PermissionHookStage>,
        cancel: Option<&CancellationToken>,
        mut on_executed: impl FnMut(
            &mut Cow<'_, HookInput>,
            Result<ExecutedHook, String>,
            HookErrorPolicy,
            Option<&PluginClient>,
        ) -> HookDispatchOutcome<T>,
    ) -> Option<T> {
        if stage != Some(PermissionHookStage::Classifier) {
            for hook in &self.hooks {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return None;
                }
                if !hook.matches_input(input.as_ref()) {
                    continue;
                }

                let started = Instant::now();
                let raw = execute_hook(hook, input.as_ref(), cancel).await;
                let duration_ms = elapsed_millis(started);
                if matches!(raw, Err(HookError::Cancelled { .. })) {
                    tracing::debug!(
                        event = hook_event_name(input.event),
                        tool = input.tool_name.as_deref(),
                        source_kind = "command",
                        source = %format_command_source(&hook.command),
                        duration_ms,
                        "hook cancelled"
                    );
                    return None;
                }
                let exit_code = log_exit_code(&raw);
                let executed = raw.map_err(|err| err.to_string());
                let outcome = on_executed(&mut input, executed, hook.on_error, None);
                log_hook_execution(
                    input.as_ref(),
                    &HookLogMeta {
                        matchers: &hook.matchers,
                        source_kind: "command",
                        source: format_command_source(&hook.command),
                        exit_code,
                        error: outcome.error,
                        duration_ms,
                        on_error: hook.on_error,
                        decision: outcome.decision,
                        intervened: outcome.intervened,
                    },
                );

                if let Some(short_circuit) = outcome.short_circuit {
                    return Some(short_circuit);
                }
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return None;
                }
                if !stage.is_none_or(|expected| sub.effective_stage() == expected) {
                    continue;
                }
                if !subscription_matches(sub, input.event, matcher_target(input.as_ref())) {
                    continue;
                }

                let started = Instant::now();
                let executed = match plugin.invoke_hook_cancellable(input.as_ref(), cancel).await {
                    Ok(result) => Ok(executed_hook_from_plugin(result)),
                    Err(PluginError::Cancelled) => {
                        tracing::debug!(
                            event = hook_event_name(input.event),
                            tool = input.tool_name.as_deref(),
                            source_kind = "plugin",
                            source = %plugin.manifest().name,
                            duration_ms = elapsed_millis(started),
                            "hook cancelled"
                        );
                        return None;
                    }
                    Err(err) => Err(err.to_string()),
                };
                let duration_ms = elapsed_millis(started);
                let outcome = on_executed(&mut input, executed, sub.on_error, Some(plugin));
                log_hook_execution(
                    input.as_ref(),
                    &HookLogMeta {
                        matchers: &sub.matchers,
                        source_kind: "plugin",
                        source: plugin.manifest().name.clone(),
                        exit_code: None,
                        error: outcome.error,
                        duration_ms,
                        on_error: sub.on_error,
                        decision: outcome.decision,
                        intervened: outcome.intervened,
                    },
                );

                if let Some(short_circuit) = outcome.short_circuit {
                    return Some(short_circuit);
                }
            }
        }

        None
    }
}

struct HookDispatchOutcome<T> {
    decision: &'static str,
    intervened: bool,
    error: Option<String>,
    short_circuit: Option<T>,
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

    macro_rules! emit {
        ($level:ident, $msg:literal) => {
            tracing::$level!(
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
                $msg
            );
        };
    }

    if error.is_some() {
        emit!(warn, "hook execution failed");
    } else if meta.intervened {
        emit!(info, "hook intervened");
    } else {
        emit!(debug, "hook completed");
    }
}

#[derive(Default)]
struct HookAccumulator {
    system_message: Option<String>,
    updated_input: Option<Value>,
    context_tags: Vec<String>,
    preserved_context: Option<String>,
    preserved_context_tags: Vec<String>,
    first_error: Option<String>,
}

impl HookAccumulator {
    fn apply(
        &mut self,
        current_input: &mut Cow<'_, HookInput>,
        executed: Result<ExecutedHook, String>,
        on_error: HookErrorPolicy,
    ) -> Option<HookOutcome> {
        match executed {
            Ok(ExecutedHook {
                outcome:
                    ExecutedOutcome::Allow {
                        system_message,
                        updated_input,
                        context_tags,
                        preserved_context,
                        preserved_context_tags,
                    },
                ..
            }) => {
                if current_input.event == HookEvent::PreToolUse
                    && let Some(updated) = updated_input
                {
                    current_input.to_mut().tool_input = Some(updated.clone());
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

                for tag in context_tags {
                    if !tag.is_empty() && !self.context_tags.contains(&tag) {
                        self.context_tags.push(tag);
                    }
                }

                if let Some(block) = preserved_context
                    && !block.trim().is_empty()
                {
                    match &mut self.preserved_context {
                        Some(existing) => {
                            existing.push_str("\n\n");
                            existing.push_str(&block);
                        }

                        None => self.preserved_context = Some(block),
                    }
                }

                for tag in preserved_context_tags {
                    if !tag.is_empty() && !self.preserved_context_tags.contains(&tag) {
                        self.preserved_context_tags.push(tag);
                    }
                }

                None
            }

            Ok(ExecutedHook {
                outcome: ExecutedOutcome::Block { reason },
                ..
            }) => Some(HookOutcome::Block { reason }),

            Err(message) => {
                if on_error == HookErrorPolicy::Block && is_blocking_event(current_input.event) {
                    Some(HookOutcome::Block { reason: message })
                } else {
                    self.first_error.get_or_insert(message);
                    None
                }
            }
        }
    }

    fn into_outcome(self) -> HookOutcome {
        if self.system_message.is_some()
            || self.updated_input.is_some()
            || !self.context_tags.is_empty()
            || self.preserved_context.is_some()
            || !self.preserved_context_tags.is_empty()
        {
            return HookOutcome::Allow {
                system_message: self.system_message,
                updated_input: self.updated_input,
                context_tags: self.context_tags,
                preserved_context: self.preserved_context,
                preserved_context_tags: self.preserved_context_tags,
            };
        }
        if let Some(message) = self.first_error {
            return HookOutcome::Error { message };
        }
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    }
}

fn extract_permission_outcome(
    executed: Result<ExecutedHook, String>,
    on_error: HookErrorPolicy,
) -> Option<PermissionHookOutcome> {
    match executed {
        Ok(ExecutedHook {
            outcome: ExecutedOutcome::Block { reason },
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

/// Returns `true` when `sub` applies to `event` and optional matcher `target`
/// (`tool_name` on tool events, or `wait_kind` on [`HookEvent::PromptWait`]).
pub(crate) fn subscription_matches(
    sub: &PluginHookSubscription,
    event: HookEvent,
    target: Option<&str>,
) -> bool {
    sub.event == event && matches_tool_matchers(&sub.matchers, target)
}

/// Matches a list of glob `matchers` patterns against an optional matcher `target`
/// (`tool_name` on tool events, or `wait_kind` on [`HookEvent::PromptWait`]).
pub(crate) fn matches_tool_matchers(matchers: &[String], target: Option<&str>) -> bool {
    if matchers.is_empty() || matchers.iter().any(|pattern| pattern == "*") {
        return true;
    }
    let Some(name) = target else {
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
            outcome: ExecutedOutcome::Allow { updated_input, .. },
            ..
        }) => {
            let modified_input = event == HookEvent::PreToolUse && updated_input.is_some();
            ("allow", modified_input, None)
        }
        Ok(ExecutedHook {
            outcome: ExecutedOutcome::Block { .. },
            ..
        }) => ("block", true, None),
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

fn permission_log_outcome(
    outcome: Option<&PermissionHookOutcome>,
    had_error: bool,
) -> (&'static str, bool) {
    match outcome {
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Allow,
            ..
        }) => ("allow", false),
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            ..
        }) => ("deny", true),
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Ask,
            ..
        }) => ("ask", false),
        None if had_error => ("error", false),
        None => ("none", false),
    }
}

fn matcher_target(input: &HookInput) -> Option<&str> {
    match input.event {
        HookEvent::PromptWait => input.wait_kind.map(prompt_wait_kind_name),
        _ => input.tool_name.as_deref(),
    }
}

const fn prompt_wait_kind_name(kind: PromptWaitKind) -> &'static str {
    match kind {
        PromptWaitKind::IdlePrompt => "idle_prompt",
        PromptWaitKind::PermissionConfirm => "permission_confirm",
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
    truncate_chars_with_marker(&command.join(" "), MAX_LOG_SOURCE_CHARS, "")
}

#[cfg(test)]
mod tests;
