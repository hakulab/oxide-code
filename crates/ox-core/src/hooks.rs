//! Out-of-process command hooks for agent lifecycle events.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

/// Default execution timeout for a command hook (30 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;

/// Lifecycle event at which a command hook executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    /// Fired before a tool call executes. May block or modify input.
    PreToolUse,
    /// Fired after a tool call finishes executing.
    PostToolUse,
    /// Fired when the agent loop finishes.
    Stop,
}

/// Configuration for a single out-of-process command hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional tool name filter (`"*"` or exact tool name) for tool events.
    pub matcher: Option<String>,
    /// Executable and arguments invoked when the hook fires.
    pub command: Vec<String>,
    /// Optional execution timeout in milliseconds (defaults to [`DEFAULT_HOOK_TIMEOUT_MS`]).
    pub timeout_ms: Option<u64>,
}

impl HookConfig {
    /// Returns `true` when this hook applies to `event` and optional `tool_name`.
    pub fn matches(&self, event: HookEvent, tool_name: Option<&str>) -> bool {
        if self.event != event {
            return false;
        }

        match (&self.matcher, tool_name) {
            (None, _) => true,
            (Some(pattern), _) if pattern == "*" => true,
            (Some(pattern), Some(name)) => pattern == name,
            (Some(_), None) => false,
        }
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
}

impl HookInput {
    /// Constructs a [`HookEvent::PreToolUse`] payload.
    pub fn pre_tool_use(
        cwd: impl Into<PathBuf>,
        tool_name: impl Into<String>,
        tool_input: Value,
    ) -> Self {
        Self {
            event: HookEvent::PreToolUse,
            cwd: cwd.into(),
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            tool_output: None,
            tool_is_error: None,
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
            event: HookEvent::PostToolUse,
            cwd: cwd.into(),
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            tool_output: Some(tool_output.into()),
            tool_is_error: Some(tool_is_error),
        }
    }

    /// Constructs a [`HookEvent::Stop`] payload.
    pub fn stop(cwd: impl Into<PathBuf>) -> Self {
        Self {
            event: HookEvent::Stop,
            cwd: cwd.into(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            tool_is_error: None,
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

/// Executes configured out-of-process command hooks for agent lifecycle events.
#[derive(Debug, Default, Clone)]
pub struct HookRunner {
    hooks: Vec<HookConfig>,
}

impl HookRunner {
    /// Creates a new [`HookRunner`] with the given hook definitions.
    pub fn new(hooks: Vec<HookConfig>) -> Self {
        Self { hooks }
    }

    /// Returns `true` when no hooks are configured.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Runs all hooks matching `input` in order.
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

            match execute_hook(hook, &current_input).await {
                Ok(HookOutcome::Allow {
                    system_message,
                    updated_input,
                }) => {
                    if current_input.event == HookEvent::PreToolUse
                        && let Some(updated) = updated_input
                    {
                        current_input.tool_input = Some(updated.clone());
                        merged_updated_input = Some(updated);
                    }

                    if let Some(msg) = system_message {
                        match &mut merged_system_message {
                            Some(existing) => {
                                existing.push('\n');
                                existing.push_str(&msg);
                            }

                            None => merged_system_message = Some(msg),
                        }
                    }
                }

                Ok(outcome @ (HookOutcome::Block { .. } | HookOutcome::Error { .. })) => {
                    return outcome;
                }

                Err(err) => {
                    return HookOutcome::Error {
                        message: err.to_string(),
                    };
                }
            }
        }

        HookOutcome::Allow {
            system_message: merged_system_message,
            updated_input: merged_updated_input,
        }
    }
}

async fn execute_hook(hook: &HookConfig, input: &HookInput) -> Result<HookOutcome, HookError> {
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
            Ok(HookOutcome::Block { reason })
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

fn parse_allow_stdout(stdout: &str) -> HookOutcome {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return HookOutcome::Allow {
            system_message: None,
            updated_input: None,
        };
    }

    let Ok(envelope) = serde_json::from_str::<HookStdoutEnvelope>(trimmed) else {
        return HookOutcome::Allow {
            system_message: None,
            updated_input: None,
        };
    };

    let (additional_context, updated_input) = match envelope.hook_specific_output {
        Some(specific) => (specific.additional_context, specific.updated_input),
        None => (None, None),
    };

    let system_message = match (envelope.system_message, additional_context) {
        (Some(sys), Some(ctx)) => Some(format!("{sys}\n{ctx}")),
        (Some(sys), None) => Some(sys),
        (None, Some(ctx)) => Some(ctx),
        (None, None) => None,
    };

    HookOutcome::Allow {
        system_message,
        updated_input,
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
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        DEFAULT_HOOK_TIMEOUT_MS, HookConfig, HookEvent, HookInput, HookOutcome, HookRunner,
    };

    fn sh_hook(event: HookEvent, matcher: Option<&str>, script: &str) -> HookConfig {
        HookConfig {
            event,
            matcher: matcher.map(str::to_owned),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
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
                system_message: Some("note 1\ncontext 1\nnote 2".into()),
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
        }]);
        assert!(matches!(
            timeout_runner.run(&input).await,
            HookOutcome::Error { message } if message.contains("timed out")
        ));
    }
}
