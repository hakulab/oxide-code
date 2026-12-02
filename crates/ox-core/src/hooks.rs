//! Out-of-process command hooks for agent lifecycle events.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::plugin::{PluginClient, PluginHookResult};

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
    pub fn pre_compact(cwd: impl Into<PathBuf>) -> Self {
        Self::bare(HookEvent::PreCompact, cwd)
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

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookStdoutEnvelope {
    system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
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
        let mut current_input = input.clone();
        let mut merged_system_message: Option<String> = None;
        let mut merged_updated_input: Option<Value> = None;

        for hook in &self.hooks {
            if !hook.matches(current_input.event, current_input.tool_name.as_deref()) {
                continue;
            }

            if let Some(short_circuit) = apply_executed_outcome(
                execute_hook(hook, &current_input)
                    .await
                    .map_err(|err| err.to_string()),
                hook.on_error,
                &mut current_input,
                &mut merged_system_message,
                &mut merged_updated_input,
            ) {
                return short_circuit;
            }
        }

        for plugin in &self.plugins {
            for sub in &plugin.manifest().hooks {
                if !sub.matches(current_input.event, current_input.tool_name.as_deref()) {
                    continue;
                }

                let executed = plugin
                    .invoke_hook(&current_input)
                    .await
                    .map(executed_hook_from_plugin)
                    .map_err(|err| err.to_string());
                if let Some(short_circuit) = apply_executed_outcome(
                    executed,
                    sub.on_error,
                    &mut current_input,
                    &mut merged_system_message,
                    &mut merged_updated_input,
                ) {
                    return short_circuit;
                }
            }
        }

        HookOutcome::Allow {
            system_message: merged_system_message,
            updated_input: merged_updated_input,
        }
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

fn apply_executed_outcome(
    executed: Result<ExecutedHook, String>,
    on_error: HookErrorPolicy,
    current_input: &mut HookInput,
    merged_system_message: &mut Option<String>,
    merged_updated_input: &mut Option<Value>,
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
            if current_input.event == HookEvent::PreToolUse
                && let Some(updated) = updated_input
            {
                current_input.tool_input = Some(updated.clone());
                *merged_updated_input = Some(updated);
            }

            if let Some(msg) = system_message {
                match merged_system_message {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&msg);
                    }

                    None => *merged_system_message = Some(msg),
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
                    current_input.event,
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

fn executed_hook_from_plugin(result: PluginHookResult) -> ExecutedHook {
    if result.block {
        let reason = result
            .reason
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| "blocked by hook".to_owned());
        return ExecutedHook {
            outcome: HookOutcome::Block { reason },
            permission: None,
        };
    }

    executed_hook_from_fields(result.system_message, result.hook_specific_output)
}

struct ExecutedHook {
    outcome: HookOutcome,
    permission: Option<PermissionHookOutcome>,
}

async fn execute_hook(hook: &HookConfig, input: &HookInput) -> Result<ExecutedHook, HookError> {
    let (program, args) = hook.command.split_first().ok_or(HookError::EmptyCommand)?;
    let payload = serde_json::to_vec(input)?;

    let mut child = Command::new(program)
        .args(args)
        .current_dir(&input.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| HookError::Spawn {
            program: program.clone(),
            source,
        })?;

    let stdin = child.stdin.take();
    let timeout_ms = hook.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS);
    let write_stdin = async move {
        if let Some(mut stdin) = stdin {
            if let Err(source) = stdin.write_all(&payload).await
                && source.kind() != ErrorKind::BrokenPipe
            {
                return Err(source);
            }
            drop(stdin);
        }
        Ok(())
    };

    let (write_res, output_res) = tokio::time::timeout(hook.timeout(), async {
        tokio::join!(write_stdin, child.wait_with_output())
    })
    .await
    .map_err(|_| HookError::Timeout {
        program: program.clone(),
        timeout_ms,
    })?;

    write_res.map_err(|source| HookError::Io {
        program: program.clone(),
        source,
    })?;

    let output = output_res.map_err(|source| HookError::Io {
        program: program.clone(),
        source,
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    match output.status.code() {
        Some(0) => Ok(parse_allow_stdout(&stdout)),

        Some(2) => {
            let reason =
                pick_message(&stderr, &stdout).unwrap_or_else(|| "blocked by hook".to_owned());
            Ok(ExecutedHook {
                outcome: HookOutcome::Block { reason },
                permission: None,
            })
        }

        _ => {
            let message = pick_message(&stderr, &stdout).unwrap_or_default();
            Err(HookError::ExitStatus {
                program: program.clone(),
                status: output.status.to_string(),
                message,
            })
        }
    }
}

fn parse_allow_stdout(stdout: &str) -> ExecutedHook {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return ExecutedHook {
            outcome: HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            },
            permission: None,
        };
    }

    let Ok(envelope) = serde_json::from_str::<HookStdoutEnvelope>(trimmed) else {
        return ExecutedHook {
            outcome: HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            },
            permission: None,
        };
    };

    executed_hook_from_fields(envelope.system_message, envelope.hook_specific_output)
}

fn executed_hook_from_fields(
    envelope_system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
) -> ExecutedHook {
    let (additional_context, updated_input, permission) = match hook_specific_output {
        Some(specific) => {
            let permission = specific
                .permission_decision
                .map(|decision| PermissionHookOutcome {
                    decision,
                    reason: specific.permission_decision_reason,
                });
            (
                specific.additional_context,
                specific.updated_input,
                permission,
            )
        }

        None => (None, None, None),
    };

    let system_message = match (envelope_system_message, additional_context) {
        (Some(sys), Some(ctx)) => Some(format!("{sys}\n{ctx}")),
        (Some(sys), None) => Some(sys),
        (None, Some(ctx)) => Some(ctx),
        (None, None) => None,
    };

    ExecutedHook {
        outcome: HookOutcome::Allow {
            system_message,
            updated_input,
        },
        permission,
    }
}

fn pick_message(stderr: &str, stdout: &str) -> Option<String> {
    let err_trimmed = stderr.trim();
    if !err_trimmed.is_empty() {
        return Some(err_trimmed.to_owned());
    }

    let out_trimmed = stdout.trim();
    if !out_trimmed.is_empty() {
        return Some(out_trimmed.to_owned());
    }

    None
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        DEFAULT_HOOK_TIMEOUT_MS, HookConfig, HookErrorPolicy, HookEvent, HookInput, HookOutcome,
        HookRunner, PermissionDecision, PermissionHookOutcome,
    };

    fn sh_hook(event: HookEvent, matcher: Option<&str>, script: &str) -> HookConfig {
        HookConfig {
            event,
            matcher: matcher.map(str::to_owned),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }
    }

    #[test]
    fn hook_config_matches_event_and_tool_name() {
        let any_tool = sh_hook(HookEvent::PreToolUse, None, "exit 0");
        assert!(any_tool.matches(HookEvent::PreToolUse, Some("bash")));
        assert!(any_tool.matches(HookEvent::PreToolUse, None));
        assert!(!any_tool.matches(HookEvent::PostToolUse, Some("bash")));

        let wildcard = sh_hook(HookEvent::PreToolUse, Some("*"), "exit 0");
        assert!(wildcard.matches(HookEvent::PreToolUse, Some("read")));

        let exact = sh_hook(HookEvent::PreToolUse, Some("bash"), "exit 0");
        assert!(exact.matches(HookEvent::PreToolUse, Some("bash")));
        assert!(!exact.matches(HookEvent::PreToolUse, Some("read")));
        assert!(!exact.matches(HookEvent::PreToolUse, None));

        let prefix_glob = sh_hook(HookEvent::PreToolUse, Some("mcp__*"), "exit 0");
        assert!(prefix_glob.matches(HookEvent::PreToolUse, Some("mcp__git_status")));
        assert!(prefix_glob.matches(HookEvent::PreToolUse, Some("mcp__")));
        assert!(!prefix_glob.matches(HookEvent::PreToolUse, Some("bash")));

        let read_glob = sh_hook(HookEvent::PreToolUse, Some("read*"), "exit 0");
        assert!(read_glob.matches(HookEvent::PreToolUse, Some("read")));
        assert!(read_glob.matches(HookEvent::PreToolUse, Some("read_file")));
        assert!(!read_glob.matches(HookEvent::PreToolUse, Some("write")));

        let multi_glob = sh_hook(HookEvent::PreToolUse, Some("*_edit_*"), "exit 0");
        assert!(multi_glob.matches(HookEvent::PreToolUse, Some("mcp_edit_file")));
        assert!(!multi_glob.matches(HookEvent::PreToolUse, Some("edit")));
    }

    #[test]
    fn hook_config_timeout_uses_default_when_unset() {
        let mut cfg = sh_hook(HookEvent::Stop, None, "exit 0");
        assert_eq!(
            cfg.timeout().as_millis(),
            u128::from(DEFAULT_HOOK_TIMEOUT_MS)
        );

        cfg.timeout_ms = Some(250);
        assert_eq!(cfg.timeout().as_millis(), 250);
    }

    #[test]
    fn hook_input_constructors_populate_expected_fields() {
        let start = HookInput::session_start("/tmp");
        assert_eq!(start.event, HookEvent::SessionStart);
        assert!(start.prompt.is_none());
        assert!(start.turn.is_none());

        let end = HookInput::session_end("/tmp");
        assert_eq!(end.event, HookEvent::SessionEnd);

        let submit = HookInput::user_prompt_submit("/tmp", "hello");
        assert_eq!(submit.event, HookEvent::UserPromptSubmit);
        assert_eq!(submit.prompt.as_deref(), Some("hello"));

        let turn_end = HookInput::turn_end("/tmp", 2);
        assert_eq!(turn_end.event, HookEvent::TurnEnd);
        assert_eq!(turn_end.turn, Some(2));

        let perm = HookInput::permission_request(
            "/tmp",
            "mcp__github__list_issues",
            json!({ "repo": "ox" }),
            Some("network tool".into()),
        );
        assert_eq!(perm.event, HookEvent::PermissionRequest);
        assert_eq!(perm.tool_name.as_deref(), Some("mcp__github__list_issues"));
        assert_eq!(perm.reason.as_deref(), Some("network tool"));

        let pre_compact = HookInput::pre_compact("/tmp");
        assert_eq!(pre_compact.event, HookEvent::PreCompact);

        let subagent_stop = HookInput::subagent_stop("/tmp");
        assert_eq!(subagent_stop.event, HookEvent::SubagentStop);
    }

    #[tokio::test]
    async fn evaluate_permission_covers_allow_deny_ask_fallthrough_and_error() {
        let dir = tempdir().expect("create tempdir");
        let input = HookInput::permission_request(dir.path(), "mcp__git__status", json!({}), None);

        // No-opinion hook falls through to a decisive allow hook matched by mcp__* glob.
        let allow_runner = HookRunner::new(vec![
            sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 0"),
            sh_hook(
                HookEvent::PermissionRequest,
                Some("mcp__*"),
                r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"safe read"}}'"#,
            ),
        ]);
        assert_eq!(
            allow_runner.evaluate_permission(&input).await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Allow,
                reason: Some("safe read".into()),
            })
        );

        // Ask decision short-circuits.
        let ask_runner = HookRunner::new(vec![sh_hook(
            HookEvent::PermissionRequest,
            Some("mcp__*"),
            r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm"}}'"#,
        )]);
        assert_eq!(
            ask_runner.evaluate_permission(&input).await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Ask,
                reason: Some("confirm".into()),
            })
        );

        // Exit code 2 maps to Deny.
        let exit2_runner = HookRunner::new(vec![sh_hook(
            HookEvent::PermissionRequest,
            Some("mcp__*"),
            "printf 'blocked by policy\\n' >&2; exit 2",
        )]);
        assert_eq!(
            exit2_runner.evaluate_permission(&input).await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Deny,
                reason: Some("blocked by policy".into()),
            })
        );

        // on_error = block maps error to Deny, while on_error = allow falls through to None.
        let mut fail_closed = sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 1");
        fail_closed.on_error = HookErrorPolicy::Block;
        assert!(matches!(
            HookRunner::new(vec![fail_closed])
                .evaluate_permission(&input)
                .await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Deny,
                reason: Some(_),
            })
        ));

        let fail_open = sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 1");
        assert_eq!(
            HookRunner::new(vec![fail_open])
                .evaluate_permission(&input)
                .await,
            None
        );
    }

    #[tokio::test]
    async fn runner_allows_and_delivers_json_stdin() {
        let dir = tempdir().expect("create tempdir");
        let capture = dir.path().join("payload.json");
        let script = format!("cat > '{}'", capture.display());
        let runner = HookRunner::new(vec![sh_hook(HookEvent::PreToolUse, Some("bash"), &script)]);

        assert!(!runner.is_empty());
        let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
        let outcome = runner.run(&input).await;
        assert_eq!(
            outcome,
            HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            }
        );

        let recorded: HookInput =
            serde_json::from_str(&std::fs::read_to_string(&capture).expect("read captured stdin"))
                .expect("parse captured stdin");
        assert_eq!(recorded, input);
    }

    #[tokio::test]
    async fn runner_parses_hook_specific_output_and_chains_updated_input() {
        let dir = tempdir().expect("create tempdir");
        let first = sh_hook(
            HookEvent::PreToolUse,
            Some("bash"),
            r#"printf '{"systemMessage":"note 1","hookSpecificOutput":{"updatedInput":{"command":"echo safe"},"additionalContext":"context 1"}}'"#,
        );
        let second = sh_hook(
            HookEvent::PreToolUse,
            Some("bash"),
            r#"cat | grep -q 'echo safe' && printf '{"systemMessage":"note 2"}'"#,
        );
        let runner = HookRunner::new(vec![first, second]);

        let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));
        let outcome = runner.run(&input).await;
        assert_eq!(
            outcome,
            HookOutcome::Allow {
                system_message: Some(
                    indoc! {"
                        note 1
                        context 1
                        note 2
                    "}
                    .trim_end()
                    .into(),
                ),
                updated_input: Some(json!({ "command": "echo safe" })),
            }
        );
    }

    #[tokio::test]
    async fn runner_ignores_non_json_stdout_on_exit_zero() {
        let dir = tempdir().expect("create tempdir");
        let runner = HookRunner::new(vec![sh_hook(
            HookEvent::PostToolUse,
            None,
            "printf 'plain text log\\n'",
        )]);

        let input = HookInput::post_tool_use(dir.path(), "read", json!({}), "contents", false);
        let outcome = runner.run(&input).await;
        assert_eq!(
            outcome,
            HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            }
        );
    }

    #[tokio::test]
    async fn runner_blocks_on_exit_code_two_with_stderr_or_stdout() {
        let dir = tempdir().expect("create tempdir");
        let stderr_runner = HookRunner::new(vec![sh_hook(
            HookEvent::PreToolUse,
            Some("bash"),
            "printf 'dangerous command\\n' >&2; exit 2",
        )]);
        let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));
        assert_eq!(
            stderr_runner.run(&input).await,
            HookOutcome::Block {
                reason: "dangerous command".into(),
            }
        );

        let stdout_runner = HookRunner::new(vec![sh_hook(
            HookEvent::PreToolUse,
            Some("bash"),
            "printf 'blocked on stdout\\n'; exit 2",
        )]);
        assert_eq!(
            stdout_runner.run(&input).await,
            HookOutcome::Block {
                reason: "blocked on stdout".into(),
            }
        );

        let empty_runner = HookRunner::new(vec![sh_hook(HookEvent::PreToolUse, None, "exit 2")]);
        assert_eq!(
            empty_runner.run(&input).await,
            HookOutcome::Block {
                reason: "blocked by hook".into(),
            }
        );
    }

    #[tokio::test]
    async fn runner_honors_on_error_block_on_blocking_events() {
        let dir = tempdir().expect("create tempdir");

        let mut pre_hook = sh_hook(
            HookEvent::PreToolUse,
            Some("bash"),
            "printf 'guard crashed\\n' >&2; exit 1",
        );
        pre_hook.on_error = HookErrorPolicy::Block;
        let pre_runner = HookRunner::new(vec![pre_hook]);
        let pre_input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
        assert!(matches!(
            pre_runner.run(&pre_input).await,
            HookOutcome::Block { reason } if reason.contains("guard crashed")
        ));

        let mut prompt_hook = sh_hook(
            HookEvent::UserPromptSubmit,
            None,
            "printf 'policy error\\n' >&2; exit 1",
        );
        prompt_hook.on_error = HookErrorPolicy::Block;
        let prompt_runner = HookRunner::new(vec![prompt_hook]);
        let prompt_input = HookInput::user_prompt_submit(dir.path(), "drop table");
        assert!(matches!(
            prompt_runner.run(&prompt_input).await,
            HookOutcome::Block { reason } if reason.contains("policy error")
        ));

        // Non-blocking events still report Error even when on_error = block.
        let mut stop_hook = sh_hook(HookEvent::Stop, None, "exit 1");
        stop_hook.on_error = HookErrorPolicy::Block;
        let stop_runner = HookRunner::new(vec![stop_hook]);
        assert!(matches!(
            stop_runner.run(&HookInput::stop(dir.path())).await,
            HookOutcome::Error { .. }
        ));
    }

    #[tokio::test]
    async fn runner_reports_error_on_non_zero_empty_spawn_or_timeout() {
        let dir = tempdir().expect("create tempdir");
        let input = HookInput::stop(dir.path());

        let exit_one = HookRunner::new(vec![sh_hook(
            HookEvent::Stop,
            None,
            "printf 'boom\\n' >&2; exit 1",
        )]);
        assert!(matches!(
            exit_one.run(&input).await,
            HookOutcome::Error { message } if message.contains("boom")
        ));

        let empty_cmd = HookRunner::new(vec![HookConfig {
            event: HookEvent::Stop,
            matcher: None,
            command: Vec::new(),
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }]);
        assert!(matches!(
            empty_cmd.run(&input).await,
            HookOutcome::Error { message } if message.contains("executable name")
        ));

        let missing_bin = HookRunner::new(vec![HookConfig {
            event: HookEvent::Stop,
            matcher: None,
            command: vec!["/nonexistent/ox-hook-binary".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }]);
        assert!(matches!(
            missing_bin.run(&input).await,
            HookOutcome::Error { message } if message.contains("failed to spawn")
        ));

        let timeout_runner = HookRunner::new(vec![HookConfig {
            event: HookEvent::Stop,
            matcher: None,
            command: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            timeout_ms: Some(50),
            on_error: HookErrorPolicy::default(),
        }]);
        assert!(matches!(
            timeout_runner.run(&input).await,
            HookOutcome::Error { message } if message.contains("timed out")
        ));
    }

    async fn spawn_hook_plugin(
        name: &str,
        script: &str,
    ) -> std::sync::Arc<crate::plugin::PluginClient> {
        let cfg = crate::plugin::PluginConfig {
            name: name.into(),
            command: vec!["sh".into(), "-c".into(), script.into()],
            timeout_ms: Some(5_000),
            env: std::collections::BTreeMap::new(),
            config: serde_json::Value::Null,
        };
        std::sync::Arc::new(
            crate::plugin::PluginClient::spawn(
                &cfg,
                std::sync::Arc::new(crate::plugin::NoopHostCallback),
            )
            .await
            .expect("spawn mock hook plugin"),
        )
    }

    #[tokio::test]
    async fn runner_plugin_hooks_run_after_command_hooks_with_chaining_and_matcher() {
        let dir = tempdir().expect("create tempdir");

        let no_hooks_plugin = spawn_hook_plugin(
            "silent",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"silent","version":"0.1.0"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        assert!(
            HookRunner::new(Vec::new())
                .with_plugins(vec![no_hooks_plugin])
                .is_empty()
        );

        let chaining_plugin = spawn_hook_plugin(
            "chain",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"chain","version":"0.1.0","hooks":[{"event":"PreToolUse","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      case "$line" in
                        *'"step":1'*)
                          printf '{"jsonrpc":"2.0","id":2,"result":{"systemMessage":"plugin note","hookSpecificOutput":{"updatedInput":{"step":2}}}}\n'
                          ;;
                        *)
                          printf '{"jsonrpc":"2.0","id":2,"result":{"block":true,"reason":"shell hook did not run first"}}\n'
                          ;;
                      esac
                      ;;
                  esac
                done
            "#},
        )
        .await;

        let shell_hook = sh_hook(
            HookEvent::PreToolUse,
            Some("mcp__*"),
            r#"printf '{"systemMessage":"shell note","hookSpecificOutput":{"updatedInput":{"step":1}}}'"#,
        );
        let mut runner = HookRunner::new(vec![shell_hook]);
        runner.add_plugin(chaining_plugin);
        assert!(!runner.is_empty());

        let matched =
            HookInput::pre_tool_use(dir.path(), "mcp__github__list", json!({ "step": 0 }));
        let outcome = runner.run(&matched).await;
        assert_eq!(
            outcome,
            HookOutcome::Allow {
                system_message: Some("shell note\nplugin note".into()),
                updated_input: Some(json!({ "step": 2 })),
            }
        );

        let unmatched = HookInput::pre_tool_use(dir.path(), "bash", json!({ "step": 0 }));
        assert_eq!(
            runner.run(&unmatched).await,
            HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            }
        );
    }

    #[tokio::test]
    async fn runner_plugin_hooks_block_and_error_policies() {
        let dir = tempdir().expect("create tempdir");
        let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));

        let blocking_plugin = spawn_hook_plugin(
            "blocker",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"blocker","version":"0.1.0","hooks":[{"event":"PreToolUse","matcher":"bash"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"block":true,"reason":"policy forbids rm"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        let block_runner = HookRunner::new(Vec::new()).with_plugins(vec![blocking_plugin]);
        assert_eq!(
            block_runner.run(&input).await,
            HookOutcome::Block {
                reason: "policy forbids rm".into(),
            }
        );

        let fail_closed_plugin = spawn_hook_plugin(
            "fail-closed",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"fail-closed","version":"0.1.0","hooks":[{"event":"PreToolUse","matcher":"bash","on_error":"block"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"guard crashed"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        let fail_closed_runner = HookRunner::new(Vec::new()).with_plugins(vec![fail_closed_plugin]);
        assert!(matches!(
            fail_closed_runner.run(&input).await,
            HookOutcome::Block { reason } if reason.contains("guard crashed")
        ));

        let fail_open_plugin = spawn_hook_plugin(
            "fail-open",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"fail-open","version":"0.1.0","hooks":[{"event":"PreToolUse","matcher":"bash"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"soft failure"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        let fail_open_runner = HookRunner::new(Vec::new()).with_plugins(vec![fail_open_plugin]);
        assert!(matches!(
            fail_open_runner.run(&input).await,
            HookOutcome::Error { message } if message.contains("soft failure")
        ));
    }

    #[tokio::test]
    async fn runner_plugin_permission_request_decisions_and_fallthrough() {
        let dir = tempdir().expect("create tempdir");
        let input = HookInput::permission_request(dir.path(), "mcp__fs__write", json!({}), None);

        let no_opinion_plugin = spawn_hook_plugin(
            "noop",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"noop","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        let allow_plugin = spawn_hook_plugin(
            "allow",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"allow","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"trusted"}}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        let fallthrough_runner =
            HookRunner::new(Vec::new()).with_plugins(vec![no_opinion_plugin, allow_plugin]);
        assert_eq!(
            fallthrough_runner.evaluate_permission(&input).await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Allow,
                reason: Some("trusted".into()),
            })
        );

        let ask_plugin = spawn_hook_plugin(
            "ask",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"ask","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm write"}}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        assert_eq!(
            HookRunner::new(Vec::new())
                .with_plugins(vec![ask_plugin])
                .evaluate_permission(&input)
                .await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Ask,
                reason: Some("confirm write".into()),
            })
        );
    }

    #[tokio::test]
    async fn runner_plugin_permission_request_block_and_error_policies() {
        let dir = tempdir().expect("create tempdir");
        let input = HookInput::permission_request(dir.path(), "mcp__fs__write", json!({}), None);

        let block_plugin = spawn_hook_plugin(
            "block-perm",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"block-perm","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"block":true}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        assert_eq!(
            HookRunner::new(Vec::new())
                .with_plugins(vec![block_plugin])
                .evaluate_permission(&input)
                .await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Deny,
                reason: Some("blocked by hook".into()),
            })
        );

        let err_block_plugin = spawn_hook_plugin(
            "err-block",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"err-block","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*","on_error":"block"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"perm boom"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        assert!(matches!(
            HookRunner::new(Vec::new())
                .with_plugins(vec![err_block_plugin])
                .evaluate_permission(&input)
                .await,
            Some(PermissionHookOutcome {
                decision: PermissionDecision::Deny,
                reason: Some(reason),
            }) if reason.contains("perm boom")
        ));

        let err_allow_plugin = spawn_hook_plugin(
            "err-allow",
            indoc! {r#"
                while IFS= read -r line; do
                  case "$line" in
                    *'"method":"initialize"'*)
                      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"err-allow","version":"0.1.0","hooks":[{"event":"PermissionRequest","matcher":"mcp__*"}]}}\n'
                      ;;
                    *'"method":"hook/invoke"'*)
                      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"ignored"}}\n'
                      ;;
                  esac
                done
            "#},
        )
        .await;
        assert_eq!(
            HookRunner::new(Vec::new())
                .with_plugins(vec![err_allow_plugin])
                .evaluate_permission(&input)
                .await,
            None
        );
    }
}
