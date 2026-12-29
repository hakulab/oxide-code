//! `bash` tool for executing shell commands with timeout, process-group cleanup, output
//! truncation, and spill-to-file support.

mod capture;
mod output;

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use ox_protocol::plugin::ToolDefinition;
use ox_sys::process::ProcessGroupChild;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use self::capture::ForegroundReaders;
pub(crate) use self::capture::{DRAIN_TIMEOUT, MAX_SPILL_BYTES, StreamCapture};
use self::output::{BackgroundStartReason, build_tool_output, format_background_started_output};
pub(crate) use self::output::{Termination, format_signal_summary};
use crate::tasks::{ActiveSlotGuard, AdoptTaskRequest, SpawnTaskRequest};
use crate::{
    SandboxRuntime, ToolContext, ToolDisplay, ToolError, ToolOutput, parse_args,
    sanitize_single_line,
};

const DEFAULT_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_secs: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
    description: Option<String>,
    #[serde(default = "default_sandbox")]
    sandbox: bool,
    reason: Option<String>,
}

fn default_sandbox() -> bool {
    true
}

/// Returns the manifest definition for the `bash` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "bash".to_owned(),
        description: "Execute a shell command via `sh -c` in the workspace directory.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command string to execute."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional hard timeout in seconds. When omitted, foreground commands automatically move to a background task after 120 seconds (background commands are unbounded unless specified)."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "When true, run the command asynchronously in the background and return immediately with a task_id and output_path."
                },
                "description": {
                    "type": "string",
                    "description": "Optional short description of the command shown in background task status."
                },
                "sandbox": {
                    "type": "boolean",
                    "description": "When true (default), execute inside the host OS sandbox when enabled. Set to false only when a command requires host resources blocked by the sandbox (requires a non-empty reason and explicit user approval)."
                },
                "reason": {
                    "type": "string",
                    "description": "Required non-empty justification when sandbox is false, shown in the user approval prompt."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: false,
        parallel_safe: false,
        backgroundable: true,
        subagent_only: false,
        display_arg: Some("command".to_owned()),
    }
}

/// Builds a non-interactive `sh -c` [`Command`] rooted at `cwd` with piped stdout and stderr,
/// routed through `sandbox` when provided.
pub(crate) fn build_bash_command(
    command: &str,
    cwd: &Path,
    session_id: Option<&str>,
    sandbox: Option<&SandboxRuntime>,
) -> Result<Command, ToolError> {
    let mut cmd = if let Some(runtime) = sandbox {
        runtime.build_bash_command(command, cwd)?
    } else {
        let mut shell = Command::new("sh");
        shell
            .arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null());
        shell
    };
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("EDITOR", "true")
        .env("GIT_EDITOR", "true")
        .env("VISUAL", "true");
    if let Some(session_id) = session_id {
        cmd.env("OX_SESSION_ID", session_id);
    } else {
        cmd.env_remove("OX_SESSION_ID");
    }
    Ok(cmd)
}

/// Runs a shell command in its own Unix process group rooted at `ctx.cwd`, terminating the entire
/// process group on timeout, cancellation, or dropped execution.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    execute_with_default_timeout(ctx, args, Duration::from_secs(DEFAULT_TIMEOUT_SECS)).await
}

async fn execute_with_default_timeout(
    ctx: &ToolContext,
    args: Value,
    default_timeout: Duration,
) -> Result<ToolOutput, ToolError> {
    let args: BashArgs = parse_args(args)?;

    if args.timeout_secs == Some(0) {
        return Err(ToolError::InvalidArgs(
            "timeout_secs must be greater than 0".into(),
        ));
    }

    if !args.sandbox
        && args
            .reason
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
    {
        return Err(ToolError::InvalidArgs(
            "reason must be a non-empty string when sandbox is false".into(),
        ));
    }

    if ctx.cancel.is_cancelled() {
        let mut display = ToolDisplay::default().with_preview("cancelled");
        if let Some(summary) = sanitize_single_line(&args.command) {
            display = display.with_summary(summary);
        }
        return Ok(ToolOutput::error("[cancelled]").with_display(display));
    }

    if args.run_in_background {
        let started = ctx
            .tasks
            .spawn(SpawnTaskRequest {
                command: &args.command,
                cwd: &ctx.cwd,
                description: args.description,
                timeout_secs: args.timeout_secs,
                session_id: ctx.session_id.clone(),
                agent_id: ctx.agent_id.clone(),
                sandbox: args.sandbox.then(|| ctx.sandbox.clone()).flatten(),
                notifications: ctx.notifications.clone(),
                cancel: ctx.cancel.child_token(),
            })
            .await?;
        return Ok(format_background_started_output(
            started,
            BackgroundStartReason::Explicit,
        ));
    }

    execute_foreground(ctx, args, default_timeout).await
}

async fn execute_foreground(
    ctx: &ToolContext,
    args: BashArgs,
    default_timeout: Duration,
) -> Result<ToolOutput, ToolError> {
    let timeout_duration = args
        .timeout_secs
        .map_or(default_timeout, Duration::from_secs);
    let timeout_display_secs = args
        .timeout_secs
        .unwrap_or_else(|| default_timeout.as_secs().max(1));

    let active_sandbox = ctx.sandbox.as_deref().filter(|_| args.sandbox);
    let mut cmd = build_bash_command(
        &args.command,
        &ctx.cwd,
        ctx.session_id.as_deref(),
        active_sandbox,
    )?;
    let mut child = ProcessGroupChild::spawn(&mut cmd).map_err(ToolError::Io)?;
    let mut readers = ForegroundReaders::spawn(&mut child, active_sandbox.is_some());

    let sleep = tokio::time::sleep(timeout_duration);
    tokio::pin!(sleep);
    let mut detach_slots_exhausted = false;

    let termination = loop {
        enum StopReason {
            Cancelled,
            ManualDetach,
            TimedOut,
            Exited(std::io::Result<ExitStatus>),
        }

        let stop = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => StopReason::Cancelled,
            () = ctx.detach.cancelled(), if !detach_slots_exhausted => StopReason::ManualDetach,
            () = &mut sleep => StopReason::TimedOut,
            res = readers.wait_for_exit(&mut child) => StopReason::Exited(res),
        };

        match stop {
            StopReason::Exited(res) => {
                let status = res.map_err(ToolError::Io)?;
                let (stdout_capture, stderr_capture) =
                    readers.take_captures().map_err(ToolError::Io)?;
                return Ok(build_tool_output(
                    &args.command,
                    stdout_capture,
                    stderr_capture,
                    Termination::from_exit_status(status),
                    active_sandbox,
                ));
            }
            StopReason::Cancelled => break Termination::Cancelled,
            StopReason::ManualDetach => {
                let Ok(slot) = ctx.tasks.reserve_slot() else {
                    detach_slots_exhausted = true;
                    continue;
                };
                return adopt_foreground_process(
                    ctx,
                    slot,
                    &args,
                    args.timeout_secs,
                    child,
                    readers,
                    BackgroundStartReason::ManualDetach,
                )
                .await;
            }
            StopReason::TimedOut => {
                if args.timeout_secs.is_none()
                    && let Ok(slot) = ctx.tasks.reserve_slot()
                {
                    return adopt_foreground_process(
                        ctx,
                        slot,
                        &args,
                        None,
                        child,
                        readers,
                        BackgroundStartReason::AutoPromoted(timeout_display_secs),
                    )
                    .await;
                }
                break Termination::TimedOut(timeout_display_secs);
            }
        }
    };

    child.terminate().await;
    let (stdout_capture, stderr_capture) = readers.drain_all().await;

    Ok(build_tool_output(
        &args.command,
        stdout_capture,
        stderr_capture,
        termination,
        None,
    ))
}

async fn adopt_foreground_process(
    ctx: &ToolContext,
    slot: ActiveSlotGuard<'_>,
    args: &BashArgs,
    timeout_secs: Option<u64>,
    child: ProcessGroupChild,
    readers: ForegroundReaders,
    reason: BackgroundStartReason,
) -> Result<ToolOutput, ToolError> {
    let ((stdout_reader, stdout_capture), (stderr_reader, stderr_capture)) =
        readers.detach_all().await;
    let started = ctx
        .tasks
        .adopt(
            slot,
            AdoptTaskRequest {
                command: &args.command,
                description: args.description.clone(),
                timeout_secs,
                session_id: ctx.session_id.clone(),
                agent_id: ctx.agent_id.clone(),
                sandbox: args.sandbox.then(|| ctx.sandbox.clone()).flatten(),
                notifications: ctx.notifications.clone(),
                cancel: ctx.cancel.child_token(),
                child,
                stdout: stdout_reader,
                stderr: stderr_reader,
                stdout_capture,
                stderr_capture,
            },
        )
        .await?;
    Ok(format_background_started_output(started, reason))
}

#[cfg(test)]
mod tests;
