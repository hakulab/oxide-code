//! Bash exit termination status, bounded output formatting, and display construction.

use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;

use indoc::formatdoc;

use super::capture::{SpillFile, SpillResult, StreamCapture};
use crate::display::clamped_text_block;
use crate::sandbox::DenialDetector;
use crate::tasks::StartedTask;
use crate::{
    DisplayBlock, DisplayField, MAX_OUTPUT_BYTES, SandboxRuntime, TRUNCATION_NOTICE, ToolDisplay,
    ToolOutput, sanitize_single_line,
};

#[derive(Clone, Copy)]
pub(super) enum BackgroundStartReason {
    Explicit,
    ManualDetach,
    AutoPromoted(u64),
}

pub(super) fn format_background_started_output(
    started: StartedTask,
    reason: BackgroundStartReason,
) -> ToolOutput {
    let task_id = &started.task_id;
    let output_path = started.output_path.display().to_string();
    let (headline, preview) = match reason {
        BackgroundStartReason::Explicit => (
            format!("Started background bash task `{task_id}`."),
            format!("background ({task_id})"),
        ),
        BackgroundStartReason::ManualDetach => (
            format!("Moved bash command to background task `{task_id}`."),
            format!("moved to background ({task_id})"),
        ),
        BackgroundStartReason::AutoPromoted(secs) => (
            format!(
                "Command exceeded the {secs}s foreground wait and was moved to background task `{task_id}`."
            ),
            format!("auto-backgrounded after {secs}s ({task_id})"),
        ),
    };
    let content = formatdoc! {"
        {headline}
        output_path: {output_path}
        Use `bash_output` to inspect output or `bash_stop` to terminate it."
    };
    let display = ToolDisplay::default()
        .with_summary(started.label)
        .with_preview(preview)
        .with_block(DisplayBlock::Fields {
            title: None,
            fields: vec![
                DisplayField {
                    key: "task_id".to_owned(),
                    value: started.task_id,
                },
                DisplayField {
                    key: "output_path".to_owned(),
                    value: output_path,
                },
            ],
        });
    ToolOutput::ok(content).with_display(display)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Termination {
    Exited(i32),
    Signaled(i32),
    TimedOut(u64),
    Cancelled,
}

impl Termination {
    pub(crate) fn from_exit_status(status: ExitStatus) -> Self {
        if let Some(code) = status.code() {
            Self::Exited(code)
        } else if let Some(sig) = status.signal() {
            Self::Signaled(sig)
        } else {
            Self::Signaled(0)
        }
    }

    fn is_success(self) -> bool {
        matches!(self, Self::Exited(0))
    }

    pub(crate) fn exited_unsuccessfully(self) -> bool {
        matches!(self, Self::Exited(code) if code != 0)
    }
}

pub(super) fn build_tool_output(
    command: &str,
    stdout_capture: StreamCapture,
    stderr_capture: StreamCapture,
    termination: Termination,
    sandbox: Option<&SandboxRuntime>,
) -> ToolOutput {
    let stdout = String::from_utf8_lossy(&stdout_capture.bytes);
    let stderr = String::from_utf8_lossy(&stderr_capture.bytes);

    let (stdout_spill, stderr_spill) = if termination == Termination::Cancelled {
        (None, None)
    } else {
        (
            stdout_capture.spill.and_then(SpillFile::keep),
            stderr_capture.spill.and_then(SpillFile::keep),
        )
    };

    let spill_notice = format_spill_notice(
        stdout_spill.as_ref(),
        stderr_spill.as_ref(),
        !stdout.is_empty(),
        !stderr.is_empty(),
    );
    let sandbox_hint = sandbox
        .filter(|_| termination.exited_unsuccessfully())
        .and_then(|runtime| {
            if stdout_capture.denial.is_some() || stderr_capture.denial.is_some() {
                let denied = stdout_capture
                    .denial
                    .as_ref()
                    .is_some_and(DenialDetector::matched)
                    || stderr_capture
                        .denial
                        .as_ref()
                        .is_some_and(DenialDetector::matched);
                denied.then(|| runtime.bash_denial_hint())
            } else {
                runtime.bash_failure_hint(&stdout, &stderr)
            }
        });
    let sandbox_footer = sandbox_hint
        .as_deref()
        .map(|hint| format!("[sandbox: {hint}]"));

    let content = format_bounded_output(
        &stdout,
        &stderr,
        stderr_capture.truncated,
        termination,
        spill_notice.as_deref(),
        sandbox_footer.as_deref(),
        MAX_OUTPUT_BYTES,
    );

    let display = build_bash_display(&BashDisplayInput {
        command,
        stdout: &stdout,
        stdout_truncated: stdout_capture.truncated,
        stderr: &stderr,
        stderr_truncated: stderr_capture.truncated,
        termination,
        stdout_spill: stdout_spill.as_ref(),
        stderr_spill: stderr_spill.as_ref(),
        sandbox_hint: sandbox_hint.as_deref(),
    });

    ToolOutput {
        content,
        is_error: !termination.is_success(),
        display: Some(display),
        file_changes: Vec::new(),
    }
}

fn format_spill_notice(
    stdout_spill: Option<&SpillResult>,
    stderr_spill: Option<&SpillResult>,
    stdout_non_empty: bool,
    stderr_non_empty: bool,
) -> Option<String> {
    match (stdout_spill, stderr_spill) {
        (Some(out), Some(err)) => Some(format!(
            "{}\n{}",
            format_single_spill("full stdout", out),
            format_single_spill("full stderr", err),
        )),
        (Some(out), None) => {
            let label = if stderr_non_empty {
                "full stdout"
            } else {
                "full output"
            };
            Some(format_single_spill(label, out))
        }
        (None, Some(err)) => {
            let label = if stdout_non_empty {
                "full stderr"
            } else {
                "full output"
            };
            Some(format_single_spill(label, err))
        }
        (None, None) => None,
    }
}

fn format_single_spill(label: &str, spill: &SpillResult) -> String {
    let path = spill.path.display();
    if spill.capped {
        format!("[{label} saved to {path} (capped at 10 MiB)]")
    } else {
        format!("[{label} saved to {path}]")
    }
}

pub(super) fn format_bounded_output(
    stdout: &str,
    stderr: &str,
    stderr_truncated: bool,
    termination: Termination,
    spill_notice: Option<&str>,
    sandbox_hint: Option<&str>,
    max_bytes: usize,
) -> String {
    let full = format_output(stdout, stderr, termination);
    if !stderr_truncated
        && spill_notice.is_none()
        && sandbox_hint.is_none()
        && full.len() <= max_bytes
    {
        return full;
    }

    let status_line = format_status_line(termination);
    let footer_len = spill_notice.map_or(0, |s| s.len() + 1)
        + status_line.as_ref().map_or(0, |s| s.len() + 1)
        + sandbox_hint.map_or(0, |s| s.len() + 1);
    let body_budget = max_bytes.saturating_sub(footer_len);

    let mut body = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => {
            let overhead = "stdout:\n".len() + "\nstderr:\n".len();
            let content_budget = body_budget.saturating_sub(overhead);
            let stderr_cap = (content_budget / 2).max(content_budget.saturating_sub(stdout.len()));
            let stderr_part = truncate_utf8_tail(stderr, stderr_cap, stderr_truncated);
            let stdout_cap = content_budget.saturating_sub(stderr_part.len());
            let stdout_part = truncate_utf8(stdout, stdout_cap);
            formatdoc! {"
                stdout:
                {stdout_part}
                stderr:
                {stderr_part}"
            }
        }

        (false, true) => truncate_utf8(stdout, body_budget),

        (true, false) => {
            let stderr_cap = body_budget.saturating_sub("stderr:\n".len());
            format!(
                "stderr:\n{}",
                truncate_utf8_tail(stderr, stderr_cap, stderr_truncated)
            )
        }

        (true, true) => String::new(),
    };

    append_footer_line(&mut body, spill_notice);
    append_footer_line(&mut body, status_line.as_deref());
    append_footer_line(&mut body, sandbox_hint);

    body
}

fn format_output(stdout: &str, stderr: &str, termination: Termination) -> String {
    let mut body = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => formatdoc! {"
            stdout:
            {stdout}
            stderr:
            {stderr}"
        },
        (false, true) => stdout.to_owned(),
        (true, false) => format!("stderr:\n{stderr}"),
        (true, true) => String::new(),
    };

    let status_line = format_status_line(termination);
    append_footer_line(&mut body, status_line.as_deref());

    body
}

fn format_status_line(termination: Termination) -> Option<String> {
    match termination {
        Termination::Exited(0) => None,
        Termination::Exited(code) => Some(format!("[exit status: {code}]")),
        Termination::Signaled(sig) => Some(format_signal_status(sig)),
        Termination::TimedOut(secs) => Some(format!("[timed out after {secs}s]")),
        Termination::Cancelled => Some("[cancelled]".to_owned()),
    }
}

fn format_signal_status(sig: i32) -> String {
    match signal_name(sig) {
        Some(name) => format!("[terminated by signal {sig} ({name})]"),
        None if sig > 0 => format!("[terminated by signal {sig}]"),
        None => "[terminated by signal]".to_owned(),
    }
}

fn append_footer_line(body: &mut String, line: Option<&str>) {
    if let Some(line) = line {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(line);
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }

    let end = input.floor_char_boundary(max_bytes);
    let mut truncated = input[..end].to_owned();
    truncated.push_str(TRUNCATION_NOTICE);
    truncated
}

fn truncate_utf8_tail(input: &str, max_bytes: usize, already_truncated: bool) -> String {
    if !already_truncated && input.len() <= max_bytes {
        return input.to_owned();
    }

    let start = input.ceil_char_boundary(input.len().saturating_sub(max_bytes));
    format!("... [stderr truncated]\n{}", &input[start..])
}

struct BashDisplayInput<'a> {
    command: &'a str,
    stdout: &'a str,
    stdout_truncated: bool,
    stderr: &'a str,
    stderr_truncated: bool,
    termination: Termination,
    stdout_spill: Option<&'a SpillResult>,
    stderr_spill: Option<&'a SpillResult>,
    sandbox_hint: Option<&'a str>,
}

fn build_bash_display(input: &BashDisplayInput<'_>) -> ToolDisplay {
    let &BashDisplayInput {
        command,
        stdout,
        stdout_truncated,
        stderr,
        stderr_truncated,
        termination,
        stdout_spill,
        stderr_spill,
        sandbox_hint,
    } = input;
    let preview = match termination {
        Termination::Exited(0) => {
            let line_count = stdout.lines().count() + stderr.lines().count();
            match line_count {
                0 => "exit 0".to_owned(),
                1 => "1 line".to_owned(),
                n => format!("{n} lines"),
            }
        }
        Termination::Exited(code) => format!("exit {code}"),
        Termination::Signaled(sig) => format_signal_summary(sig),
        Termination::TimedOut(secs) => format!("timed out after {secs}s"),
        Termination::Cancelled => "cancelled".to_owned(),
    };

    let mut display = ToolDisplay::default().with_preview(preview);
    if let Some(summary) = sanitize_single_line(command) {
        display = display.with_summary(summary);
    }

    if !stdout.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stderr.is_empty()).then(|| "stdout".to_owned()),
            stdout,
            false,
            stdout_truncated,
        ));
    }

    if !stderr.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stdout.is_empty()).then(|| "stderr".to_owned()),
            stderr,
            true,
            stderr_truncated,
        ));
    }

    let mut meta_fields = Vec::new();
    if let Some(out) = stdout_spill {
        meta_fields.push(DisplayField {
            key: "stdout log".to_owned(),
            value: out.path.display().to_string(),
        });
    }
    if let Some(err) = stderr_spill {
        meta_fields.push(DisplayField {
            key: "stderr log".to_owned(),
            value: err.path.display().to_string(),
        });
    }
    if let Some(hint) = sandbox_hint {
        meta_fields.push(DisplayField {
            key: "sandbox".to_owned(),
            value: hint.to_owned(),
        });
    }
    if !meta_fields.is_empty() {
        display = display.with_block(DisplayBlock::Fields {
            title: None,
            fields: meta_fields,
        });
    }

    display
}

pub(crate) fn format_signal_summary(sig: i32) -> String {
    match signal_name(sig) {
        Some(name) => name.to_owned(),
        None if sig > 0 => format!("signal {sig}"),
        None => "signaled".to_owned(),
    }
}

fn signal_name(sig: i32) -> Option<&'static str> {
    match sig {
        1 => Some("SIGHUP"),
        2 => Some("SIGINT"),
        3 => Some("SIGQUIT"),
        6 => Some("SIGABRT"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        13 => Some("SIGPIPE"),
        14 => Some("SIGALRM"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}
