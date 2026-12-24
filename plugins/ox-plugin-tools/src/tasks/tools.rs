//! Deferred `bash_output` and `bash_stop` tool definitions, handlers, and output formatting.

use std::fmt::Write as _;
use std::time::Duration;

use indoc::formatdoc;
use ox_protocol::plugin::{TaskFinalState, ToolDefinition};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CancelTaskOutcome, TaskRunStatus, TaskSnapshot};
use crate::display::clamped_text_block;
use crate::{
    DisplayBlock, DisplayField, MAX_OUTPUT_BYTES, ToolContext, ToolDisplay, ToolError, ToolOutput,
    parse_args,
};

/// Maximum wait duration accepted by `bash_output`'s `wait_secs` parameter.
const MAX_WAIT_SECS: u64 = 60;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashOutputArgs {
    task_id: String,
    tail_lines: Option<usize>,
    wait_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashStopArgs {
    task_id: String,
}

/// Returns the manifest definition for the deferred `bash_output` tool.
pub(crate) fn output_spec() -> ToolDefinition {
    ToolDefinition {
        name: "bash_output".to_owned(),
        description: "Read buffered tail output, status, exit code, and output_path for a background bash task.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task ID returned by `bash` with `run_in_background: true`."
                },
                "tail_lines": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of trailing lines to return per stream."
                },
                "wait_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_WAIT_SECS,
                    "description": "Optional seconds to wait for the task to finish before reading (defaults to 0, non-blocking)."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        }),
        deferred: true,
        read_only: true,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("task_id".to_owned()),
    }
}

/// Returns the manifest definition for the deferred `bash_stop` tool.
pub(crate) fn stop_spec() -> ToolDefinition {
    ToolDefinition {
        name: "bash_stop".to_owned(),
        description: "Stop a running background bash task and terminate its process group."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task ID to stop."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        }),
        deferred: true,
        read_only: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("task_id".to_owned()),
    }
}

/// Executes the `bash_output` tool.
pub(crate) async fn execute_output(
    ctx: &ToolContext,
    args: Value,
) -> Result<ToolOutput, ToolError> {
    let args: BashOutputArgs = parse_args(args)?;

    let task_id = args.task_id.trim();
    if task_id.is_empty() {
        return Err(ToolError::InvalidArgs("task_id must not be empty".into()));
    }
    if args.tail_lines == Some(0) {
        return Err(ToolError::InvalidArgs("tail_lines must be >= 1".into()));
    }
    if let Some(wait_secs) = args.wait_secs
        && wait_secs > MAX_WAIT_SECS
    {
        return Err(ToolError::InvalidArgs(format!(
            "wait_secs must be <= {MAX_WAIT_SECS}"
        )));
    }

    let Some(entry) = ctx.tasks.get_entry(task_id) else {
        return Err(ToolError::PreconditionFailed(format!(
            "unknown background task: {task_id}"
        )));
    };

    if let Some(wait_secs) = args.wait_secs
        && wait_secs > 0
    {
        let mut done_rx = entry.done_rx.clone();
        if !*done_rx.borrow() {
            tokio::select! {
                () = ctx.cancel.cancelled() => {}
                _ = tokio::time::timeout(Duration::from_secs(wait_secs), done_rx.wait_for(|done| *done)) => {}
            }
        }
    }

    let snapshot = entry.snapshot();
    Ok(format_task_output(task_id, &snapshot, args.tail_lines))
}

/// Executes the `bash_stop` tool.
pub(crate) async fn execute_stop(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: BashStopArgs = parse_args(args)?;

    let task_id = args.task_id.trim();
    if task_id.is_empty() {
        return Err(ToolError::InvalidArgs("task_id must not be empty".into()));
    }

    match ctx.tasks.cancel_task(task_id).await {
        CancelTaskOutcome::Cancelled => {
            let display = ToolDisplay::default()
                .with_summary(task_id.to_owned())
                .with_preview("stopped");
            Ok(
                ToolOutput::ok(format!("Stopped background task `{task_id}`."))
                    .with_display(display),
            )
        }
        CancelTaskOutcome::AlreadyFinished(summary) => {
            let display = ToolDisplay::default()
                .with_summary(task_id.to_owned())
                .with_preview(format!("already finished ({summary})"));
            Ok(ToolOutput::ok(format!(
                "Background task `{task_id}` already finished ({summary})."
            ))
            .with_display(display))
        }
        CancelTaskOutcome::NotFound => Err(ToolError::PreconditionFailed(format!(
            "unknown background task: {task_id}"
        ))),
    }
}

pub(super) fn format_task_output(
    task_id: &str,
    snapshot: &TaskSnapshot,
    tail_lines: Option<usize>,
) -> ToolOutput {
    let (status_line, exit_code, preview) = match &snapshot.status {
        TaskRunStatus::Running => ("running".to_owned(), None, "running".to_owned()),
        TaskRunStatus::Finished {
            state,
            exit_code,
            summary,
        } => {
            let state_label = match state {
                TaskFinalState::Completed => "completed",
                TaskFinalState::Failed => "failed",
                TaskFinalState::Cancelled => "cancelled",
            };
            (
                format!("{state_label} ({summary})"),
                *exit_code,
                summary.clone(),
            )
        }
    };

    let (stdout_view, stdout_sliced) = slice_tail_lines(&snapshot.stdout, tail_lines);
    let (stderr_view, stderr_sliced) = slice_tail_lines(&snapshot.stderr, tail_lines);
    let stdout_truncated = snapshot.stdout_truncated || stdout_sliced;
    let stderr_truncated = snapshot.stderr_truncated || stderr_sliced;

    let path_str = snapshot.output_path.display().to_string();
    let elapsed_secs = snapshot.elapsed.as_secs();
    let mut header = formatdoc! {"
        task_id: {task_id}
        status: {status_line}"
    };
    if let Some(code) = exit_code {
        _ = write!(header, "\nexit_code: {code}");
    }
    _ = write!(
        header,
        "\nelapsed: {elapsed_secs}s\noutput_path: {path_str}"
    );

    let cap_note = if snapshot.log_capped {
        " (log capped at 10 MiB)"
    } else {
        ""
    };
    let truncation_footer = format!("\n\n[output truncated. Full log at {path_str}{cap_note}]");
    let sandbox_footer = snapshot
        .sandbox_hint
        .as_deref()
        .map(|hint| format!("\n\n[sandbox: {hint}]"));
    let content = format_bounded_task_content(
        &BoundedTaskContent {
            header: &header,
            stdout_view,
            stderr_view,
            stdout_truncated,
            stderr_truncated,
            truncation_footer: &truncation_footer,
            sandbox_footer: sandbox_footer.as_deref(),
        },
        MAX_OUTPUT_BYTES,
    );

    let mut display = ToolDisplay::default()
        .with_summary(task_id.to_owned())
        .with_preview(preview);

    if !stdout_view.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stderr_view.is_empty()).then(|| "stdout".to_owned()),
            stdout_view,
            false,
            stdout_truncated,
        ));
    }
    if !stderr_view.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stdout_view.is_empty()).then(|| "stderr".to_owned()),
            stderr_view,
            true,
            stderr_truncated,
        ));
    }
    let mut meta_fields = vec![DisplayField {
        key: "output_path".to_owned(),
        value: path_str,
    }];
    if let Some(hint) = &snapshot.sandbox_hint {
        meta_fields.push(DisplayField {
            key: "sandbox".to_owned(),
            value: hint.clone(),
        });
    }
    display = display.with_block(DisplayBlock::Fields {
        title: None,
        fields: meta_fields,
    });

    ToolOutput::ok(content).with_display(display)
}

fn slice_tail_lines(text: &str, tail_lines: Option<usize>) -> (&str, bool) {
    let Some(limit) = tail_lines else {
        return (text, false);
    };
    let mut starts: Vec<usize> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        starts.push(offset);
        offset += line.len();
    }
    if starts.len() <= limit {
        return (text, false);
    }
    let start = starts[starts.len() - limit];
    (&text[start..], true)
}

struct BoundedTaskContent<'a> {
    header: &'a str,
    stdout_view: &'a str,
    stderr_view: &'a str,
    stdout_truncated: bool,
    stderr_truncated: bool,
    truncation_footer: &'a str,
    sandbox_footer: Option<&'a str>,
}

fn format_bounded_task_content(input: &BoundedTaskContent<'_>, max_bytes: usize) -> String {
    let &BoundedTaskContent {
        header,
        stdout_view,
        stderr_view,
        stdout_truncated,
        stderr_truncated,
        truncation_footer,
        sandbox_footer,
    } = input;
    let stdout_overhead = if stdout_view.is_empty() {
        0
    } else {
        "\n\nstdout:\n".len()
    };
    let stderr_overhead = if stderr_view.is_empty() {
        0
    } else {
        "\n\nstderr:\n".len()
    };
    let already_truncated = stdout_truncated || stderr_truncated;
    let sandbox_len = sandbox_footer.map_or(0, str::len);
    let raw_len = header.len()
        + stdout_overhead
        + stdout_view.len()
        + stderr_overhead
        + stderr_view.len()
        + if already_truncated {
            truncation_footer.len()
        } else {
            0
        }
        + sandbox_len;

    let mut content = String::from(header);
    if raw_len <= max_bytes {
        if !stdout_view.is_empty() {
            _ = write!(content, "\n\nstdout:\n{stdout_view}");
        }
        if !stderr_view.is_empty() {
            _ = write!(content, "\n\nstderr:\n{stderr_view}");
        }
        if already_truncated {
            content.push_str(truncation_footer);
        }
        if let Some(footer) = sandbox_footer {
            content.push_str(footer);
        }
        return content;
    }

    let body_budget =
        max_bytes.saturating_sub(header.len() + truncation_footer.len() + sandbox_len);
    match (stdout_view.is_empty(), stderr_view.is_empty()) {
        (false, false) if body_budget >= stdout_overhead + stderr_overhead => {
            let content_budget = body_budget - stdout_overhead - stderr_overhead;
            let stderr_cap =
                (content_budget / 2).max(content_budget.saturating_sub(stdout_view.len()));
            let stderr_part = slice_utf8_tail(stderr_view, stderr_cap);
            let stdout_cap = content_budget.saturating_sub(stderr_part.len());
            let stdout_part = slice_utf8_tail(stdout_view, stdout_cap);
            _ = write!(
                content,
                "\n\nstdout:\n{stdout_part}\n\nstderr:\n{stderr_part}"
            );
        }
        (false, true) if body_budget >= stdout_overhead => {
            let stdout_part = slice_utf8_tail(stdout_view, body_budget - stdout_overhead);
            _ = write!(content, "\n\nstdout:\n{stdout_part}");
        }
        (true, false) if body_budget >= stderr_overhead => {
            let stderr_part = slice_utf8_tail(stderr_view, body_budget - stderr_overhead);
            _ = write!(content, "\n\nstderr:\n{stderr_part}");
        }
        _ => {}
    }

    content.push_str(truncation_footer);
    if let Some(footer) = sandbox_footer {
        content.push_str(footer);
    }
    content
}

fn slice_utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    &text[text.ceil_char_boundary(text.len().saturating_sub(max_bytes))..]
}
