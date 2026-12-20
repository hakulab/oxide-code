//! `bash` tool for executing shell commands with timeout, process-group cleanup, output
//! truncation, and spill-to-file support.

use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use indoc::formatdoc;
use ox_protocol::plugin::ToolDefinition;
use ox_sys::process::ProcessGroupChild;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempPath;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio::task::{AbortHandle, JoinHandle};

use crate::display::clamped_text_block;
use crate::tasks::SpawnTaskRequest;
use crate::{
    BoundedLogWriter, DisplayBlock, DisplayField, MAX_OUTPUT_BYTES, TRUNCATION_NOTICE, ToolContext,
    ToolDisplay, ToolError, ToolOutput, parse_args, sanitize_single_line,
};

const DEFAULT_TIMEOUT_SECS: u64 = 120;

pub(crate) const MAX_SPILL_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_secs: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
    description: Option<String>,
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
                    "description": "Optional timeout in seconds (defaults to 120 for foreground commands, unbounded for background commands unless specified)."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "When true, run the command asynchronously in the background and return immediately with a task_id and output_path."
                },
                "description": {
                    "type": "string",
                    "description": "Optional short description of the command shown in background task status."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: false,
        display_arg: Some("command".to_owned()),
    }
}

/// Builds a non-interactive `sh -c` [`Command`] rooted at `cwd` with piped stdout and stderr.
pub(crate) fn build_shell_command(command: &str, cwd: &Path, session_id: Option<&str>) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("EDITOR", "true")
        .env("GIT_EDITOR", "true")
        .env("VISUAL", "true");
    if let Some(session_id) = session_id {
        cmd.env("OX_SESSION_ID", session_id);
    } else {
        cmd.env_remove("OX_SESSION_ID");
    }
    cmd
}

/// Runs a shell command in its own Unix process group rooted at `ctx.cwd`, terminating the entire
/// process group on timeout, cancellation, or dropped execution.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: BashArgs = parse_args(args)?;

    if args.timeout_secs == Some(0) {
        return Err(ToolError::InvalidArgs(
            "timeout_secs must be greater than 0".into(),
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
                notifications: ctx.notifications.clone(),
                cancel: ctx.cancel.child_token(),
            })
            .await?;

        let task_id = &started.task_id;
        let output_path = started.output_path.display().to_string();
        let content = formatdoc! {"
            Started background bash task `{task_id}`.
            output_path: {output_path}
            Use `bash_output` to inspect output or `bash_stop` to terminate it."
        };
        let display = ToolDisplay::default()
            .with_summary(started.label)
            .with_preview(format!("background ({task_id})"))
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
        return Ok(ToolOutput::ok(content).with_display(display));
    }

    let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let mut cmd = build_shell_command(&args.command, &ctx.cwd, ctx.session_id.as_deref());
    let mut child = ProcessGroupChild::spawn(&mut cmd)?;

    let stdout = child.take_stdout().expect("stdout piped");
    let stderr = child.take_stderr().expect("stderr piped");

    let mut stdout_task = ReaderTask::new(tokio::spawn(capture_stream(stdout, CaptureMode::Head)));
    let mut stderr_task = ReaderTask::new(tokio::spawn(capture_stream(stderr, CaptureMode::Tail)));

    let mut readers_guard =
        AbortReadersGuard::new(stdout_task.abort_handle(), stderr_task.abort_handle());

    let termination = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => Termination::Cancelled,
        () = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {
            Termination::TimedOut(timeout_secs)
        }
        res = async {
            tokio::join!(stdout_task.wait(), stderr_task.wait());
            let status = child.wait().await?;
            readers_guard.disarm();
            Ok::<_, std::io::Error>(status)
        } => {
            let status = res?;
            let stdout_capture = stdout_task.take_result()?;
            let stderr_capture = stderr_task.take_result()?;
            return Ok(build_tool_output(
                &args.command,
                stdout_capture,
                stderr_capture,
                Termination::from_exit_status(status),
            ));
        }
    };

    child.terminate().await;

    let (stdout_capture, stderr_capture) = tokio::join!(
        stdout_task.drain(DRAIN_TIMEOUT),
        stderr_task.drain(DRAIN_TIMEOUT),
    );
    readers_guard.disarm();

    Ok(build_tool_output(
        &args.command,
        stdout_capture,
        stderr_capture,
        termination,
    ))
}

struct ReaderTask {
    handle: Option<JoinHandle<std::io::Result<StreamCapture>>>,
    output: Option<std::io::Result<StreamCapture>>,
}

impl ReaderTask {
    fn new(handle: JoinHandle<std::io::Result<StreamCapture>>) -> Self {
        Self {
            handle: Some(handle),
            output: None,
        }
    }

    fn abort_handle(&self) -> AbortHandle {
        self.handle
            .as_ref()
            .expect("reader handle present before completion")
            .abort_handle()
    }

    async fn wait(&mut self) {
        if let Some(handle) = self.handle.as_mut() {
            let res = handle.await.map_err(join_to_io).and_then(|inner| inner);
            self.handle = None;
            self.output = Some(res);
        }
    }

    fn take_result(mut self) -> std::io::Result<StreamCapture> {
        self.output
            .take()
            .unwrap_or_else(|| Ok(StreamCapture::default()))
    }

    async fn drain(mut self, timeout: Duration) -> StreamCapture {
        if let Some(output) = self.output.take() {
            return output.unwrap_or_default();
        }
        let Some(mut handle) = self.handle.take() else {
            return StreamCapture::default();
        };
        match tokio::time::timeout(timeout, &mut handle).await {
            Ok(Ok(Ok(capture))) => capture,
            Ok(Ok(Err(_)) | Err(_)) => StreamCapture::default(),
            Err(_) => {
                handle.abort();
                StreamCapture::default()
            }
        }
    }
}

struct AbortReadersGuard {
    stdout_abort: Option<AbortHandle>,
    stderr_abort: Option<AbortHandle>,
}

impl AbortReadersGuard {
    fn new(stdout_abort: AbortHandle, stderr_abort: AbortHandle) -> Self {
        Self {
            stdout_abort: Some(stdout_abort),
            stderr_abort: Some(stderr_abort),
        }
    }

    fn disarm(&mut self) {
        self.stdout_abort = None;
        self.stderr_abort = None;
    }
}

impl Drop for AbortReadersGuard {
    fn drop(&mut self) {
        if let Some(abort) = self.stdout_abort.take() {
            abort.abort();
        }
        if let Some(abort) = self.stderr_abort.take() {
            abort.abort();
        }
    }
}

fn join_to_io(err: tokio::task::JoinError) -> std::io::Error {
    std::io::Error::other(err)
}

#[derive(Debug, Default)]
struct StreamCapture {
    bytes: Vec<u8>,
    truncated: bool,
    spill: Option<SpillFile>,
}

#[derive(Debug)]
struct SpillFile {
    path: TempPath,
    capped: bool,
}

impl SpillFile {
    fn keep(self) -> Option<SpillResult> {
        let path = self.path.keep().ok()?;
        Some(SpillResult {
            path,
            capped: self.capped,
        })
    }
}

#[derive(Debug, Clone)]
struct SpillResult {
    path: PathBuf,
    capped: bool,
}

struct SpillWriter {
    sink: Option<(BoundedLogWriter, TempPath)>,
    max_bytes: usize,
    failed: bool,
}

impl SpillWriter {
    fn new(max_bytes: usize) -> Self {
        Self {
            sink: None,
            max_bytes,
            failed: false,
        }
    }

    fn is_active(&self) -> bool {
        self.sink.is_some()
    }

    async fn start(&mut self, first: &[u8], second: &[u8]) {
        if self.sink.is_some() || self.failed {
            return;
        }
        let created = tokio::task::spawn_blocking(|| {
            tempfile::Builder::new()
                .prefix("ox-bash-")
                .suffix(".log")
                .tempfile()
        })
        .await;
        match created {
            Ok(Ok(tmp)) => {
                let (std_file, path) = tmp.into_parts();
                let file = tokio::fs::File::from_std(std_file);
                self.sink = Some((BoundedLogWriter::new(file, self.max_bytes), path));
                self.write_chunk(first).await;
                self.write_chunk(second).await;
            }
            Ok(Err(_)) | Err(_) => {
                self.failed = true;
            }
        }
    }

    async fn write_chunk(&mut self, data: &[u8]) {
        if self.failed || data.is_empty() {
            return;
        }
        let Some((writer, _)) = self.sink.as_mut() else {
            return;
        };

        _ = writer.write_chunk(data).await;
        if writer.has_failed() {
            self.sink = None;
            self.failed = true;
        }
    }

    async fn finish(mut self) -> Option<SpillFile> {
        let (mut writer, path) = self.sink.take()?;
        if !writer.finish().await {
            return None;
        }
        Some(SpillFile {
            path,
            capped: writer.is_capped(),
        })
    }
}

#[derive(Clone, Copy)]
enum CaptureMode {
    Head,
    Tail,
}

async fn capture_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    mode: CaptureMode,
) -> std::io::Result<StreamCapture> {
    let mut head_buf = Vec::new();
    let mut tail_buf = VecDeque::new();
    let mut spill = SpillWriter::new(MAX_SPILL_BYTES);
    let mut total_seen: usize = 0;
    let mut chunk = vec![0u8; 8192];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        total_seen = total_seen.saturating_add(n);

        if spill.is_active() {
            spill.write_chunk(slice).await;
        } else if total_seen > MAX_OUTPUT_BYTES {
            match mode {
                CaptureMode::Head => spill.start(&head_buf, &[]).await,
                CaptureMode::Tail => {
                    let (first, second) = tail_buf.as_slices();
                    spill.start(first, second).await;
                }
            }
            spill.write_chunk(slice).await;
        }

        match mode {
            CaptureMode::Head => {
                // Retain one byte past MAX_OUTPUT_BYTES so format_bounded_output detects truncation.
                let head_limit = MAX_OUTPUT_BYTES + 1;
                if head_buf.len() < head_limit {
                    let to_copy = slice.len().min(head_limit - head_buf.len());
                    head_buf.extend_from_slice(&slice[..to_copy]);
                }
            }
            CaptureMode::Tail => {
                if slice.len() >= MAX_OUTPUT_BYTES {
                    tail_buf.clear();
                    tail_buf.extend(&slice[slice.len() - MAX_OUTPUT_BYTES..]);
                } else {
                    let overflow = (tail_buf.len() + slice.len()).saturating_sub(MAX_OUTPUT_BYTES);
                    if overflow > 0 {
                        tail_buf.drain(..overflow);
                    }
                    tail_buf.extend(slice);
                }
            }
        }
    }

    let bytes = match mode {
        CaptureMode::Head => head_buf,
        CaptureMode::Tail => Vec::from(tail_buf),
    };

    Ok(StreamCapture {
        bytes,
        truncated: total_seen > MAX_OUTPUT_BYTES,
        spill: spill.finish().await,
    })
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
}

fn build_tool_output(
    command: &str,
    stdout_capture: StreamCapture,
    stderr_capture: StreamCapture,
    termination: Termination,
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

    let content = format_bounded_output(
        &stdout,
        &stderr,
        stderr_capture.truncated,
        termination,
        spill_notice.as_deref(),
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
    });

    ToolOutput {
        content,
        is_error: !termination.is_success(),
        display: Some(display),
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

fn format_bounded_output(
    stdout: &str,
    stderr: &str,
    stderr_truncated: bool,
    termination: Termination,
    spill_notice: Option<&str>,
    max_bytes: usize,
) -> String {
    let full = format_output(stdout, stderr, termination);
    if !stderr_truncated && spill_notice.is_none() && full.len() <= max_bytes {
        return full;
    }

    let status_line = format_status_line(termination);
    let footer_len =
        spill_notice.map_or(0, |s| s.len() + 1) + status_line.as_ref().map_or(0, |s| s.len() + 1);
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

    let mut spill_fields = Vec::new();
    if let Some(out) = stdout_spill {
        spill_fields.push(DisplayField {
            key: "stdout log".to_owned(),
            value: out.path.display().to_string(),
        });
    }
    if let Some(err) = stderr_spill {
        spill_fields.push(DisplayField {
            key: "stderr log".to_owned(),
            value: err.path.display().to_string(),
        });
    }
    if !spill_fields.is_empty() {
        display = display.with_block(DisplayBlock::Fields {
            title: None,
            fields: spill_fields,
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

pub(crate) fn signal_name(sig: i32) -> Option<&'static str> {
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

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_support::{format_snapshot_matrix, format_tool_output};

    fn extract_spill_path(output: &str) -> Option<PathBuf> {
        let marker = "full output saved to ";
        let rest = output.split_once(marker)?.1;
        let end = rest.find([']', ' '])?;
        Some(PathBuf::from(&rest[..end]))
    }

    #[tokio::test]
    async fn bash_spills_oversized_stdout_to_temp_file() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let out = execute(
            &ctx,
            json!({ "command": r#"awk 'BEGIN { for (i = 0; i < 80000; i++) printf "a" }'"# }),
        )
        .await
        .expect("oversized stdout");
        assert!(!out.is_error);
        assert!(out.content.contains(TRUNCATION_NOTICE));
        let spill_path = extract_spill_path(&out.content).expect("spill path in notice");
        let spilled = fs::read(&spill_path).expect("read spill file");
        assert_eq!(spilled.len(), 80_000);
        _ = fs::remove_file(&spill_path);
    }

    #[tokio::test]
    async fn bash_spills_oversized_stderr_with_tail_truncation() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let out = execute(
            &ctx,
            json!({
                "command": indoc! {r#"
                    awk 'BEGIN {
                        for (i = 0; i < 80000; i++) printf "e" > "/dev/stderr"
                        printf "TAIL_MARKER" > "/dev/stderr"
                    }'
                    exit 1"#
                }
            }),
        )
        .await
        .expect("oversized stderr");
        assert!(out.is_error);
        assert!(out.content.contains("... [stderr truncated]\n"));
        assert!(out.content.contains("TAIL_MARKER"));
        assert!(out.content.contains("[exit status: 1]"));
        let spill_path = extract_spill_path(&out.content).expect("spill path in notice");
        let spilled = fs::read(&spill_path).expect("read spill file");
        assert_eq!(spilled.len(), 80_000 + "TAIL_MARKER".len());
        _ = fs::remove_file(&spill_path);
    }

    #[test]
    fn format_bounded_output_allocates_budget_and_appends_footers() {
        let cases = [
            (
                "fits_within_budget",
                "ok\n",
                "",
                false,
                Termination::Exited(0),
                None,
                64,
                "ok\n",
            ),
            (
                "stdout_head_truncated",
                "abcdefghij",
                "",
                false,
                Termination::Exited(0),
                Some("[spill]"),
                12,
                indoc! {"
                    abcd
                    ... [output truncated]
                    [spill]"
                },
            ),
            (
                "stderr_tail_truncated",
                "",
                "prefix-TAIL",
                true,
                Termination::Exited(2),
                None,
                29,
                indoc! {"
                    stderr:
                    ... [stderr truncated]
                    TAIL
                    [exit status: 2]"
                },
            ),
            (
                "both_streams_preserve_short_stderr",
                "12345678901234567890",
                "err",
                false,
                Termination::Exited(1),
                None,
                50,
                indoc! {"
                    stdout:
                    1234567890123
                    ... [output truncated]
                    stderr:
                    err
                    [exit status: 1]"
                },
            ),
            (
                "signaled_unnamed",
                "",
                "",
                false,
                Termination::Signaled(30),
                None,
                64,
                "[terminated by signal 30]",
            ),
            (
                "signaled_unknown",
                "",
                "",
                false,
                Termination::Signaled(0),
                None,
                64,
                "[terminated by signal]",
            ),
        ];

        for (name, stdout, stderr, stderr_truncated, term, spill, max_bytes, expected) in cases {
            assert_eq!(
                format_bounded_output(stdout, stderr, stderr_truncated, term, spill, max_bytes),
                expected,
                "case `{name}`"
            );
        }
    }

    #[tokio::test]
    async fn bash_reports_signal_terminated_command() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let out = execute(&ctx, json!({ "command": "echo before; kill -9 $$" }))
            .await
            .expect("signaled command");
        assert!(out.is_error);
        assert_eq!(out.content, "before\n[terminated by signal 9 (SIGKILL)]");
    }

    #[tokio::test]
    async fn bash_preserves_early_closed_stream_output_on_timeout() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let timed_out = execute(
            &ctx,
            json!({
                "command": include_str!("../tests/fixtures/close_stdout.sh"),
                "timeout_secs": 1
            }),
        )
        .await
        .expect("timed out with early-closed stdout");
        assert!(timed_out.is_error);
        assert_eq!(
            timed_out.content,
            indoc! {"
                stdout:
                early

                stderr:
                ready
                [timed out after 1s]"
            }
        );
    }

    #[tokio::test]
    async fn bash_handles_timeout_and_pre_cancellation() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let timed_out = execute(&ctx, json!({ "command": "sleep 10", "timeout_secs": 1 }))
            .await
            .expect("timed out");
        assert!(timed_out.is_error);
        assert!(timed_out.content.contains("[timed out after 1s]"));

        let cancel = CancellationToken::new();
        cancel.cancel();
        let pre_cancelled = execute(
            &ctx.clone().with_cancel(cancel),
            json!({ "command": "echo hi" }),
        )
        .await
        .expect("pre-cancelled");
        assert!(pre_cancelled.is_error);
        assert_eq!(pre_cancelled.content, "[cancelled]");
    }

    #[tokio::test]
    async fn abort_readers_guard_aborts_readers_when_dropped_armed_and_preserves_when_disarmed() {
        let h1 = tokio::spawn(std::future::pending::<()>());
        let h2 = tokio::spawn(std::future::pending::<()>());
        {
            let _guard = AbortReadersGuard::new(h1.abort_handle(), h2.abort_handle());
        }
        let (stdout, stderr) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(h1, h2) })
                .await
                .expect("both readers must terminate when the guard drops");
        assert!(stdout.expect_err("stdout aborted").is_cancelled());
        assert!(stderr.expect_err("stderr aborted").is_cancelled());

        let (tx1, rx1) = tokio::sync::oneshot::channel::<()>();
        let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
        let h3 = tokio::spawn(async move { _ = rx1.await });
        let h4 = tokio::spawn(async move { _ = rx2.await });
        {
            let mut guard = AbortReadersGuard::new(h3.abort_handle(), h4.abort_handle());
            guard.disarm();
        }
        _ = tx1.send(());
        _ = tx2.send(());
        h3.await.expect("h3 completed after disarm");
        h4.await.expect("h4 completed after disarm");
    }

    #[test]
    fn cancelled_bash_drops_spill_files_instead_of_leaking() {
        let tmp = tempfile::Builder::new()
            .prefix("ox-bash-")
            .suffix(".log")
            .tempfile()
            .expect("create spill tempfile");
        let spill_path = tmp.path().to_path_buf();
        assert!(spill_path.exists());

        let stdout_capture = StreamCapture {
            bytes: b"partial output\n".to_vec(),
            truncated: true,
            spill: Some(SpillFile {
                path: tmp.into_temp_path(),
                capped: false,
            }),
        };

        let output = build_tool_output(
            "long-running",
            stdout_capture,
            StreamCapture::default(),
            Termination::Cancelled,
        );
        assert!(output.is_error);
        assert!(!spill_path.exists(), "cancelled spill file must be deleted");
        assert!(!output.content.contains("Full output saved to"));
    }

    #[tokio::test]
    async fn bash_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let cases = [
            (
                "zero timeout",
                json!({ "command": "echo hi", "timeout_secs": 0 }),
            ),
            ("missing command", json!({})),
            (
                "unknown field",
                json!({ "command": "echo hi", "extra": true }),
            ),
        ];
        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn bash_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let stdout_only = execute(&ctx, json!({ "command": r"printf 'hello\nworld\n'" }))
            .await
            .expect("stdout only");

        let stdout_stderr_nonzero = execute(
            &ctx,
            json!({ "command": r"printf 'out line\n'; printf 'err line\n' >&2; exit 3" }),
        )
        .await
        .expect("stdout stderr nonzero");

        let stderr_only_nonzero =
            execute(&ctx, json!({ "command": r"printf 'failed\n' >&2; exit 2" }))
                .await
                .expect("stderr only nonzero");

        insta::assert_snapshot!(format_snapshot_matrix([
            ("stdout_only", format_tool_output(&stdout_only)),
            (
                "stdout_stderr_nonzero",
                format_tool_output(&stdout_stderr_nonzero),
            ),
            (
                "stderr_only_nonzero",
                format_tool_output(&stderr_only_nonzero),
            ),
        ]));
    }

    #[tokio::test]
    async fn bash_exposes_ox_session_id_only_when_present() {
        let dir = tempdir().expect("tempdir");
        let cmd = json!({ "command": "printf '%s' \"${OX_SESSION_ID-unset}\"" });

        let with_session = execute(
            &ToolContext::new(dir.path()).with_session_id("session-42"),
            cmd.clone(),
        )
        .await
        .expect("bash with session_id");
        assert!(!with_session.is_error);
        assert_eq!(with_session.content, "session-42");

        let without_session = execute(&ToolContext::new(dir.path()), cmd)
            .await
            .expect("bash without session_id");
        assert!(!without_session.is_error);
        assert_eq!(without_session.content, "unset");

        let bg_ctx = ToolContext::new(dir.path()).with_session_id("session-42");
        let started = execute(
            &bg_ctx,
            json!({
                "command": "printf '%s' \"${OX_SESSION_ID-unset}\"",
                "run_in_background": true
            }),
        )
        .await
        .expect("background bash with session_id");
        assert!(!started.is_error);
        let bg_output =
            crate::tasks::execute_output(&bg_ctx, json!({ "task_id": "bash-1", "wait_secs": 5 }))
                .await
                .expect("wait for background bash");
        assert!(!bg_output.is_error);
        assert!(
            bg_output.content.contains("session-42"),
            "expected OX_SESSION_ID in background output, got: {}",
            bg_output.content
        );
    }
}
