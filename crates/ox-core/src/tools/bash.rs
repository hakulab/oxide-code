//! Built-in `bash` tool for executing shell commands with timeout, process-group cleanup,
//! output truncation, and spill-to-file support.

use std::collections::VecDeque;
use std::io::{BufWriter, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use async_trait::async_trait;
use indoc::formatdoc;
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};
use tokio::task::{AbortHandle, JoinHandle};

use crate::message::ToolSpec;
use crate::tools::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_OUTPUT_BYTES,
    TRUNCATION_NOTICE, Tool, ToolContext, ToolDisplay, ToolError, ToolOutput, sanitize_single_line,
    truncate_display_text,
};

/// Default command timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Maximum raw bytes written to a spill file when output exceeds [`MAX_OUTPUT_BYTES`].
const MAX_SPILL_BYTES: usize = 10 * 1024 * 1024;

/// Grace period between `SIGTERM` and `SIGKILL` when terminating a process group.
const TERM_GRACE_PERIOD: Duration = Duration::from_millis(200);

/// Maximum wait when draining reader tasks after process-group termination.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

/// Built-in tool that runs a shell command via `sh -c` in the context's working directory.
///
/// Isolates each command in its own Unix process group and terminates the entire group on
/// timeout, cancellation, or dropped execution.
#[derive(Debug, Default, Clone, Copy)]
pub struct BashTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Execute a shell command via `sh -c` in the workspace directory.".into(),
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
                        "description": "Optional timeout in seconds (defaults to 120)."
                    }
                },
                "required": ["command"]
            }),
            deferred: false,
            display_arg: Some("command".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if timeout_secs == 0 {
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

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&args.command)
            .current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("EDITOR", "true")
            .env("GIT_EDITOR", "true")
            .env("VISUAL", "true")
            .process_group(0)
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let pgid = child
            .id()
            .and_then(|raw| i32::try_from(raw).ok())
            .and_then(Pid::from_raw);

        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let mut stdout_task = tokio::spawn(read_head_with_spill(
            stdout,
            MAX_OUTPUT_BYTES + 1,
            Some(MAX_OUTPUT_BYTES),
        ));
        let mut stderr_task = tokio::spawn(read_tail_with_spill(stderr, MAX_OUTPUT_BYTES, true));

        // Declared after `child` so Rust drops this guard first, signaling `-pgid` and aborting
        // reader tasks while `child` is still un-reaped and `pgid` cannot be recycled.
        let mut pg_guard =
            ProcessGroupGuard::new(pgid, stdout_task.abort_handle(), stderr_task.abort_handle());

        let termination = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Termination::Cancelled,
            () = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {
                Termination::TimedOut(timeout_secs)
            }
            res = async {
                let (stdout_res, stderr_res) = tokio::join!(&mut stdout_task, &mut stderr_task);
                let stdout_capture = stdout_res.map_err(join_to_io)??;
                let stderr_capture = stderr_res.map_err(join_to_io)??;
                let status = child.wait().await?;
                pg_guard.disarm();
                Ok::<_, std::io::Error>((status, stdout_capture, stderr_capture))
            } => {
                let (status, stdout_capture, stderr_capture) = res?;
                return Ok(build_tool_output(
                    &args.command,
                    stdout_capture,
                    stderr_capture,
                    Termination::from_exit_status(status),
                ));
            }
        };

        terminate_process_group(&mut child, pgid).await;
        pg_guard.disarm();

        let (stdout_capture, stderr_capture) = tokio::join!(
            drain_task(&mut stdout_task, DRAIN_TIMEOUT),
            drain_task(&mut stderr_task, DRAIN_TIMEOUT),
        );

        Ok(build_tool_output(
            &args.command,
            stdout_capture,
            stderr_capture,
            termination,
        ))
    }
}

struct ProcessGroupGuard {
    pgid: Option<Pid>,
    stdout_abort: Option<AbortHandle>,
    stderr_abort: Option<AbortHandle>,
}

impl ProcessGroupGuard {
    fn new(pgid: Option<Pid>, stdout_abort: AbortHandle, stderr_abort: AbortHandle) -> Self {
        Self {
            pgid,
            stdout_abort: Some(stdout_abort),
            stderr_abort: Some(stderr_abort),
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
        self.stdout_abort = None;
        self.stderr_abort = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            _ = kill_process_group(pgid, Signal::KILL);
        }
        if let Some(abort) = self.stdout_abort.take() {
            abort.abort();
        }
        if let Some(abort) = self.stderr_abort.take() {
            abort.abort();
        }
    }
}

async fn terminate_process_group(child: &mut Child, pgid: Option<Pid>) {
    // Keep `child` un-reaped until after `SIGKILL` so the kernel pins `pgid` and never recycles
    // it to an unrelated process, and so grandchildren trapping `SIGTERM` are still killed.
    if let Some(pgid) = pgid {
        _ = kill_process_group(pgid, Signal::TERM);
    }

    tokio::time::sleep(TERM_GRACE_PERIOD).await;

    if let Some(pgid) = pgid {
        _ = kill_process_group(pgid, Signal::KILL);
    }
    _ = child.start_kill();
    _ = tokio::time::timeout(TERM_GRACE_PERIOD, child.wait()).await;
}

async fn drain_task(
    task: &mut JoinHandle<std::io::Result<StreamCapture>>,
    timeout: Duration,
) -> StreamCapture {
    match tokio::time::timeout(timeout, &mut *task).await {
        Ok(Ok(Ok(capture))) => capture,
        Ok(Ok(Err(_)) | Err(_)) => StreamCapture::default(),
        Err(_) => {
            task.abort();
            StreamCapture::default()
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
    file: NamedTempFile,
    capped: bool,
}

impl SpillFile {
    fn keep(self) -> Option<SpillResult> {
        let (_, path) = self.file.keep().ok()?;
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
    file: Option<BufWriter<NamedTempFile>>,
    max_bytes: usize,
    written: usize,
    capped: bool,
    failed: bool,
}

impl SpillWriter {
    fn new(max_bytes: usize) -> Self {
        Self {
            file: None,
            max_bytes,
            written: 0,
            capped: false,
            failed: false,
        }
    }

    fn is_active(&self) -> bool {
        self.file.is_some()
    }

    fn start(&mut self, existing: &[u8]) {
        self.start_slices(existing, &[]);
    }

    fn start_slices(&mut self, first: &[u8], second: &[u8]) {
        if self.file.is_some() || self.failed {
            return;
        }
        match tempfile::Builder::new()
            .prefix("ox-bash-")
            .suffix(".log")
            .tempfile()
        {
            Ok(tmp) => {
                self.file = Some(BufWriter::new(tmp));
                self.write_chunk(first);
                self.write_chunk(second);
            }
            Err(_) => {
                self.failed = true;
            }
        }
    }

    fn write_chunk(&mut self, data: &[u8]) {
        if self.failed || self.capped || data.is_empty() {
            return;
        }
        let Some(writer) = self.file.as_mut() else {
            return;
        };

        let remaining = self.max_bytes.saturating_sub(self.written);
        let to_write = data.len().min(remaining);
        if to_write > 0 {
            if writer.write_all(&data[..to_write]).is_err() {
                self.file = None;
                self.failed = true;
                return;
            }
            self.written += to_write;
        }
        if to_write < data.len() {
            self.capped = true;
        }
    }

    fn finish(mut self) -> Option<SpillFile> {
        let mut writer = self.file.take()?;
        writer.flush().ok()?;
        let file = writer.into_inner().ok()?;
        Some(SpillFile {
            file,
            capped: self.capped,
        })
    }
}

async fn read_head_with_spill<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    spill_threshold: Option<usize>,
) -> std::io::Result<StreamCapture> {
    let mut buf = Vec::new();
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
            spill.write_chunk(slice);
        } else if let Some(threshold) = spill_threshold
            && total_seen > threshold
        {
            spill.start(&buf);
            spill.write_chunk(slice);
        }

        if buf.len() < limit {
            let remaining = limit - buf.len();
            let to_copy = slice.len().min(remaining);
            buf.extend_from_slice(&slice[..to_copy]);
        }
    }

    Ok(StreamCapture {
        bytes: buf,
        truncated: spill_threshold.is_some_and(|threshold| total_seen > threshold),
        spill: spill.finish(),
    })
}

async fn read_tail_with_spill<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    spill_enabled: bool,
) -> std::io::Result<StreamCapture> {
    let mut buf = VecDeque::with_capacity(limit.min(8192));
    let mut spill = SpillWriter::new(MAX_SPILL_BYTES);
    let mut truncated = false;
    let mut chunk = vec![0u8; 8192];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];

        if spill_enabled {
            if spill.is_active() {
                spill.write_chunk(slice);
            } else if !truncated && buf.len().saturating_add(slice.len()) > limit {
                let (head, tail) = buf.as_slices();
                spill.start_slices(head, tail);
                spill.write_chunk(slice);
            }
        }

        if limit == 0 {
            truncated = true;
            continue;
        }
        if slice.len() >= limit {
            if !buf.is_empty() || slice.len() > limit {
                truncated = true;
            }
            buf.clear();
            buf.extend(&slice[slice.len() - limit..]);
        } else {
            let overflow = (buf.len() + slice.len()).saturating_sub(limit);
            if overflow > 0 {
                buf.drain(..overflow);
                truncated = true;
            }
            buf.extend(slice);
        }
    }

    Ok(StreamCapture {
        bytes: Vec::from(buf),
        truncated,
        spill: spill.finish(),
    })
}

fn spill_bytes(data: &[u8]) -> Option<SpillFile> {
    let mut writer = SpillWriter::new(MAX_SPILL_BYTES);
    writer.start(data);
    writer.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Termination {
    Exited(i32),
    Signaled(i32),
    TimedOut(u64),
    Cancelled,
}

impl Termination {
    fn from_exit_status(status: ExitStatus) -> Self {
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

    let combined_spill = if stdout_capture.spill.is_none()
        && stderr_capture.spill.is_none()
        && format_output(&stdout, &stderr, termination).len() > MAX_OUTPUT_BYTES
    {
        let raw = format_output(&stdout, &stderr, Termination::Exited(0));
        spill_bytes(raw.as_bytes()).and_then(SpillFile::keep)
    } else {
        None
    };

    let stdout_spill = stdout_capture.spill.and_then(SpillFile::keep);
    let stderr_spill = stderr_capture.spill.and_then(SpillFile::keep);

    let spill_notice = format_spill_notice(
        stdout_spill.as_ref(),
        stderr_spill.as_ref(),
        combined_spill.as_ref(),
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
        combined_spill: combined_spill.as_ref(),
    });

    ToolOutput {
        content,
        is_error: !termination.is_success(),
        display: Some(display),
    }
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
    combined_spill: Option<&'a SpillResult>,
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
        combined_spill,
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
        Termination::Signaled(sig) => match signal_name(sig) {
            Some(name) => name.to_owned(),
            None if sig > 0 => format!("signal {sig}"),
            None => "signaled".to_owned(),
        },
        Termination::TimedOut(secs) => format!("timed out after {secs}s"),
        Termination::Cancelled => "cancelled".to_owned(),
    };

    let mut display = ToolDisplay::default().with_preview(preview);
    if let Some(summary) = sanitize_single_line(command) {
        display = display.with_summary(summary);
    }

    if !stdout.is_empty() {
        let (snippet, display_truncated) =
            truncate_display_text(stdout, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        display = display.with_block(DisplayBlock::Text {
            title: (!stderr.is_empty()).then(|| "stdout".to_owned()),
            content: snippet,
            is_error: false,
            truncated: stdout_truncated || display_truncated,
        });
    }

    if !stderr.is_empty() {
        let (snippet, display_truncated) =
            truncate_display_text(stderr, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        display = display.with_block(DisplayBlock::Text {
            title: Some("stderr".to_owned()),
            content: snippet,
            is_error: true,
            truncated: stderr_truncated || display_truncated,
        });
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
    if let Some(all) = combined_spill {
        spill_fields.push(DisplayField {
            key: "output log".to_owned(),
            value: all.path.display().to_string(),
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

fn format_spill_notice(
    stdout_spill: Option<&SpillResult>,
    stderr_spill: Option<&SpillResult>,
    combined_spill: Option<&SpillResult>,
    stdout_non_empty: bool,
    stderr_non_empty: bool,
) -> Option<String> {
    match (stdout_spill, stderr_spill, combined_spill) {
        (Some(out), Some(err), _) => Some(format!(
            "{}\n{}",
            format_single_spill("full stdout", out),
            format_single_spill("full stderr", err),
        )),
        (Some(out), None, _) => {
            let label = if stderr_non_empty {
                "full stdout"
            } else {
                "full output"
            };
            Some(format_single_spill(label, out))
        }
        (None, Some(err), _) => {
            let label = if stdout_non_empty {
                "full stderr"
            } else {
                "full output"
            };
            Some(format_single_spill(label, err))
        }
        (None, None, Some(all)) => Some(format_single_spill("full output", all)),
        (None, None, None) => None,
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use indoc::formatdoc;
    use rustix::io::Errno;
    use rustix::process::test_kill_process;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;

    fn extract_spill_path(output: &str) -> Option<PathBuf> {
        let marker = "full output saved to ";
        let rest = output.split_once(marker)?.1;
        let end = rest.find([']', ' '])?;
        Some(PathBuf::from(&rest[..end]))
    }

    #[tokio::test]
    async fn bash_captures_stdout_stderr_and_exit_status() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let ok = tool
            .execute(&ctx, json!({ "command": "printf 'hello\\n'" }))
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert_eq!(ok.content, "hello\n");
        assert_eq!(tool.spec().display_arg.as_deref(), Some("command"));
        let ok_display = ok.display.expect("bash ok should set display");
        assert_eq!(ok_display.summary.as_deref(), Some("printf 'hello\\n'"));
        assert_eq!(ok_display.preview.as_deref(), Some("1 line"));
        assert_eq!(
            ok_display.blocks,
            vec![DisplayBlock::Text {
                title: None,
                content: "hello".into(),
                is_error: false,
                truncated: false,
            }]
        );

        let fail = tool
            .execute(
                &ctx,
                json!({ "command": "printf 'out\\n'; printf 'err\\n' >&2; exit 7" }),
            )
            .await
            .unwrap();
        assert!(fail.is_error);
        assert!(fail.content.contains("stdout:\nout\n"));
        assert!(fail.content.contains("stderr:\nerr\n"));
        assert!(fail.content.contains("[exit status: 7]"));
        let fail_display = fail.display.expect("bash fail should set display");
        assert_eq!(fail_display.preview.as_deref(), Some("exit 7"));
        assert_eq!(
            fail_display.blocks,
            vec![
                DisplayBlock::Text {
                    title: Some("stdout".into()),
                    content: "out".into(),
                    is_error: false,
                    truncated: false,
                },
                DisplayBlock::Text {
                    title: Some("stderr".into()),
                    content: "err".into(),
                    is_error: true,
                    truncated: false,
                },
            ]
        );

        // Pre-cancelled execution still produces a display summary and preview.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = tool
            .execute(
                &ctx.clone().with_cancel(cancel),
                json!({ "command": "echo hi" }),
            )
            .await
            .unwrap();
        assert!(cancelled.is_error);
        let cancel_display = cancelled.display.expect("early cancel should set display");
        assert_eq!(cancel_display.summary.as_deref(), Some("echo hi"));
        assert_eq!(cancel_display.preview.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn bash_enforces_timeout_and_preserves_partial_output() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let out = tool
            .execute(
                &ctx,
                json!({ "command": "printf 'partial-before-timeout\\n'; sleep 5", "timeout_secs": 1 }),
            )
            .await
            .expect("timeout should return error ToolOutput");

        assert!(out.is_error);
        assert!(out.content.contains("partial-before-timeout\n"));
        assert!(out.content.ends_with("[timed out after 1s]"));
    }

    #[tokio::test]
    async fn bash_kills_grandchild_processes_on_timeout() {
        let dir = tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let command = formatdoc! {"
            sleep 30 &
            echo $! > '{}'
            wait",
            pid_file.display()
        };
        let out = tool
            .execute(&ctx, json!({ "command": command, "timeout_secs": 1 }))
            .await
            .expect("timeout should return error ToolOutput");

        assert!(out.is_error);
        assert!(out.content.ends_with("[timed out after 1s]"));

        let raw_pid: i32 = fs::read_to_string(&pid_file)
            .expect("grandchild pid file written")
            .trim()
            .parse()
            .expect("valid pid");
        let grandchild = Pid::from_raw(raw_pid).expect("non-zero pid");

        let mut exited = false;
        for _ in 0..20 {
            if matches!(test_kill_process(grandchild), Err(Errno::SRCH)) {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            exited,
            "grandchild process {raw_pid} should be terminated with its process group"
        );
    }

    #[tokio::test]
    async fn bash_kills_sigterm_ignoring_grandchild_on_timeout() {
        let dir = tempdir().unwrap();
        let pid_file = dir.path().join("trapped.pid");
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let command = formatdoc! {"
            sh -c \"trap '' TERM; echo \\$\\$ > '{}'; sleep 30\" &
            wait",
            pid_file.display()
        };
        let out = tool
            .execute(&ctx, json!({ "command": command, "timeout_secs": 1 }))
            .await
            .expect("timeout should return error ToolOutput");

        assert!(out.is_error);
        assert!(out.content.ends_with("[timed out after 1s]"));

        let raw_pid: i32 = fs::read_to_string(&pid_file)
            .expect("grandchild pid file written")
            .trim()
            .parse()
            .expect("valid pid");
        let grandchild = Pid::from_raw(raw_pid).expect("non-zero pid");

        let mut exited = false;
        for _ in 0..20 {
            if matches!(test_kill_process(grandchild), Err(Errno::SRCH)) {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            exited,
            "SIGTERM-ignoring grandchild {raw_pid} should be killed by SIGKILL escalation"
        );
    }

    #[tokio::test]
    async fn bash_drop_mid_flight_kills_process_group() {
        let dir = tempdir().unwrap();
        let pid_file = dir.path().join("dropped.pid");
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let command = formatdoc! {"
            sleep 30 &
            echo $! > '{}'
            wait",
            pid_file.display()
        };

        let mut fut =
            Box::pin(tool.execute(&ctx, json!({ "command": command, "timeout_secs": 30 })));
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .is_some()
                {
                    break;
                }
                tokio::select! {
                    _ = &mut fut => panic!("command finished before drop"),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await;
        ready.expect("grandchild pid file should appear");

        let raw_pid: i32 = fs::read_to_string(&pid_file)
            .expect("grandchild pid file readable")
            .trim()
            .parse()
            .expect("valid pid");
        let grandchild = Pid::from_raw(raw_pid).expect("non-zero pid");

        drop(fut);

        let mut exited = false;
        for _ in 0..20 {
            if matches!(test_kill_process(grandchild), Err(Errno::SRCH)) {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            exited,
            "dropping execute future should kill grandchild {raw_pid} via ProcessGroupGuard"
        );
    }

    #[tokio::test]
    async fn bash_preserves_partial_output_on_cancellation() {
        let dir = tempdir().unwrap();
        let ready_file = dir.path().join("ready");
        let cancel = CancellationToken::new();
        let ctx = ToolContext::new(dir.path()).with_cancel(cancel.clone());
        let tool = BashTool;

        let command = formatdoc! {"
            printf 'partial-before-cancel\\n'
            : > '{}'
            sleep 10",
            ready_file.display()
        };

        let trigger = tokio::spawn(async move {
            for _ in 0..100 {
                if Path::new(&ready_file).exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    cancel.cancel();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        });

        let out = tool
            .execute(&ctx, json!({ "command": command, "timeout_secs": 10 }))
            .await
            .expect("cancellation should return error ToolOutput");
        trigger.await.expect("trigger task");

        assert!(out.is_error);
        assert!(out.content.contains("partial-before-cancel\n"));
        assert!(out.content.ends_with("[cancelled]"));
    }

    #[tokio::test]
    async fn bash_reports_signal_number_and_name() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let out = tool
            .execute(&ctx, json!({ "command": "kill -9 $$" }))
            .await
            .expect("signal termination should return error ToolOutput");

        assert!(out.is_error);
        assert!(out.content.contains("[terminated by signal 9 (SIGKILL)]"));
    }

    #[tokio::test]
    async fn bash_spills_oversized_stdout_to_temp_file() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;
        let sentinel = "UNIQUE_STDOUT_END_SENTINEL_54321";

        let command = formatdoc! {r#"
            awk 'BEGIN {{ for (i = 0; i < 9000; i++) printf "0123456789\n" }}'
            printf '{sentinel}\n'"#
        };
        let out = tool
            .execute(&ctx, json!({ "command": command }))
            .await
            .expect("oversized stdout should succeed");

        assert!(!out.is_error);
        assert!(out.content.contains(TRUNCATION_NOTICE));

        let spill_path =
            extract_spill_path(&out.content).expect("spill path reported in truncation notice");
        let full = fs::read_to_string(&spill_path).expect("spill file readable");
        _ = fs::remove_file(&spill_path);

        assert!(full.len() > MAX_OUTPUT_BYTES);
        assert!(full.ends_with(&format!("{sentinel}\n")));

        let display = out.display.expect("spilled stdout should set display");
        assert!(matches!(
            &display.blocks[0],
            DisplayBlock::Text {
                title: None,
                is_error: false,
                truncated: true,
                ..
            }
        ));
        assert_eq!(
            display.blocks[1],
            DisplayBlock::Fields {
                title: None,
                fields: vec![DisplayField {
                    key: "stdout log".into(),
                    value: spill_path.display().to_string(),
                }],
            }
        );
    }

    #[tokio::test]
    async fn bash_rejects_invalid_args() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let cases = [
            ("missing command", json!({})),
            (
                "zero timeout",
                json!({ "command": "true", "timeout_secs": 0 }),
            ),
            (
                "unknown field",
                json!({ "command": "echo hi", "extra": true }),
            ),
        ];
        for (label, args) in cases {
            let err = tool.execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn bash_preserves_stderr_tail_beyond_output_limit() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;
        let sentinel = "UNIQUE_STDERR_TAIL_SENTINEL_98765";

        let command = formatdoc! {r#"
            awk 'BEGIN {{ for (i = 0; i < 9000; i++) printf "0123456789\n" }}' >&2
            printf '{sentinel}\n' >&2
            exit 1"#
        };
        let out = tool
            .execute(&ctx, json!({ "command": command }))
            .await
            .unwrap();

        let spill_path = extract_spill_path(&out.content)
            .expect("expected spill path in truncated stderr output");
        assert!(spill_path.exists());
        _ = fs::remove_file(&spill_path);

        assert!(out.is_error);
        assert!(out.content.contains("... [stderr truncated]\n"));
        assert!(out.content.contains(sentinel));
        assert!(out.content.ends_with("[exit status: 1]"));

        let display = out.display.expect("spilled stderr should set display");
        assert!(matches!(
            &display.blocks[0],
            DisplayBlock::Text {
                title: Some(title),
                is_error: true,
                truncated: true,
                ..
            } if title == "stderr"
        ));
        assert_eq!(
            display.blocks[1],
            DisplayBlock::Fields {
                title: None,
                fields: vec![DisplayField {
                    key: "stderr log".into(),
                    value: spill_path.display().to_string(),
                }],
            }
        );
    }

    #[tokio::test]
    async fn read_head_with_spill_stops_buffering_at_limit() {
        let data = vec![b'a'; 20_000];
        let capture = read_head_with_spill(data.as_slice(), 100, None)
            .await
            .unwrap();
        assert_eq!(capture.bytes.len(), 100);
        assert!(capture.bytes.iter().all(|&b| b == b'a'));
        assert!(capture.spill.is_none());
    }

    #[tokio::test]
    async fn read_tail_with_spill_keeps_last_bytes_and_reports_truncation() {
        let small = read_tail_with_spill(b"hello".as_slice(), 10, false)
            .await
            .unwrap();
        assert_eq!(small.bytes, b"hello");
        assert!(!small.truncated);

        let exact = read_tail_with_spill(b"hello".as_slice(), 5, false)
            .await
            .unwrap();
        assert_eq!(exact.bytes, b"hello");
        assert!(!exact.truncated);

        let mut data = vec![b'x'; 20_000];
        data.extend_from_slice(b"TAIL_END");
        let tail = read_tail_with_spill(data.as_slice(), 16, false)
            .await
            .unwrap();
        assert!(tail.truncated);
        assert_eq!(tail.bytes, b"xxxxxxxxTAIL_END");

        let empty = read_tail_with_spill(b"abc".as_slice(), 0, false)
            .await
            .unwrap();
        assert_eq!(empty.bytes, b"");
        assert!(empty.truncated);
    }

    #[test]
    fn spill_writer_enforces_max_bytes_cap_and_cleans_up_on_drop() {
        let mut writer = SpillWriter::new(16);
        writer.start(b"0123456789");
        writer.write_chunk(b"abcdefghijklmno");

        let spill = writer.finish().expect("spill file created");
        assert!(spill.capped);

        let path = spill.file.path().to_path_buf();
        assert_eq!(
            fs::read(&path).expect("spill readable"),
            b"0123456789abcdef"
        );

        drop(spill);
        assert!(
            !path.exists(),
            "unkept spill temp file should be deleted on drop"
        );
    }

    #[test]
    fn format_spill_notice_labels_single_stream_when_sibling_is_non_empty() {
        let spill = SpillResult {
            path: PathBuf::from("/tmp/ox-bash-test.log"),
            capped: false,
        };

        assert_eq!(
            format_spill_notice(Some(&spill), None, None, true, false).as_deref(),
            Some("[full output saved to /tmp/ox-bash-test.log]"),
        );
        assert_eq!(
            format_spill_notice(Some(&spill), None, None, true, true).as_deref(),
            Some("[full stdout saved to /tmp/ox-bash-test.log]"),
        );
        assert_eq!(
            format_spill_notice(None, Some(&spill), None, false, true).as_deref(),
            Some("[full output saved to /tmp/ox-bash-test.log]"),
        );
        assert_eq!(
            format_spill_notice(None, Some(&spill), None, true, true).as_deref(),
            Some("[full stderr saved to /tmp/ox-bash-test.log]"),
        );
    }

    #[test]
    fn format_output_handles_stderr_only_signals_and_missing_newline() {
        assert_eq!(format_output("", "", Termination::Exited(0)), "");
        assert_eq!(
            format_output("", "oops", Termination::Exited(0)),
            "stderr:\noops"
        );
        assert_eq!(
            format_output("partial", "", Termination::Exited(1)),
            "partial\n[exit status: 1]"
        );
        assert_eq!(
            format_output("", "boom\n", Termination::Signaled(9)),
            "stderr:\nboom\n[terminated by signal 9 (SIGKILL)]"
        );
        assert_eq!(
            format_output("", "boom\n", Termination::Signaled(42)),
            "stderr:\nboom\n[terminated by signal 42]"
        );
        assert_eq!(
            format_output("out", "", Termination::TimedOut(5)),
            "out\n[timed out after 5s]"
        );
        assert_eq!(
            format_output("out", "", Termination::Cancelled),
            "out\n[cancelled]"
        );
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        // 2-byte UTF-8 characters ("é" is 2 bytes).
        let text = "é".repeat(10);
        let truncated = truncate_utf8(&text, 5);
        assert_eq!(truncated, format!("éé{TRUNCATION_NOTICE}"));

        // 3-byte UTF-8 characters ("中" is 3 bytes).
        let cjk = "中".repeat(10);
        let truncated_cjk = truncate_utf8(&cjk, 5);
        assert_eq!(truncated_cjk, format!("中{TRUNCATION_NOTICE}"));
    }

    #[test]
    fn format_bounded_output_preserves_stderr_and_exit_status_when_stdout_is_large() {
        let large_stdout = "x".repeat(MAX_OUTPUT_BYTES + 4096);
        let out = format_bounded_output(
            &large_stdout,
            "fatal: something broke\n",
            false,
            Termination::Exited(2),
            None,
            MAX_OUTPUT_BYTES,
        );
        assert!(out.contains(TRUNCATION_NOTICE));
        assert!(out.contains("stderr:\nfatal: something broke\n"));
        assert!(out.ends_with("[exit status: 2]"));

        // Large stderr alone also preserves its tail and exit status.
        let large_stderr = format!("{}tail-error\n", "e".repeat(1024));
        let err_only =
            format_bounded_output("", &large_stderr, false, Termination::Exited(1), None, 128);
        assert!(err_only.contains("tail-error"));
        assert!(err_only.ends_with("[exit status: 1]"));
    }
}
