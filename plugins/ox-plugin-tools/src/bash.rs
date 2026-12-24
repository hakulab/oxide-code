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
use tokio_util::sync::CancellationToken;

use crate::display::clamped_text_block;
use crate::tasks::{ActiveSlotGuard, AdoptTaskRequest, SpawnTaskRequest, StartedTask};
use crate::{
    BoundedLogWriter, DisplayBlock, DisplayField, MAX_OUTPUT_BYTES, SandboxRuntime,
    TRUNCATION_NOTICE, ToolContext, ToolDisplay, ToolError, ToolOutput, parse_args,
    sanitize_single_line,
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

pub(crate) async fn execute_with_default_timeout(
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
    let mut readers = ForegroundReaders::spawn(&mut child);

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
                agent_id: ctx.agent_id.clone(),
                notifications: ctx.notifications.clone(),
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

#[derive(Clone, Copy)]
enum BackgroundStartReason {
    Explicit,
    ManualDetach,
    AutoPromoted(u64),
}

fn format_background_started_output(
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

struct ForegroundReaders {
    detach: CancellationToken,
    stdout: ReaderTask<tokio::process::ChildStdout>,
    stderr: ReaderTask<tokio::process::ChildStderr>,
    guard: AbortReadersGuard,
}

impl ForegroundReaders {
    fn spawn(child: &mut ProcessGroupChild) -> Self {
        let stdout = child.take_stdout().expect("stdout piped");
        let stderr = child.take_stderr().expect("stderr piped");
        let detach = CancellationToken::new();
        let stdout_task = ReaderTask::new(tokio::spawn(capture_stream(
            stdout,
            CaptureMode::Head,
            detach.clone(),
        )));
        let stderr_task = ReaderTask::new(tokio::spawn(capture_stream(
            stderr,
            CaptureMode::Tail,
            detach.clone(),
        )));
        let guard = AbortReadersGuard::new(stdout_task.abort_handle(), stderr_task.abort_handle());
        Self {
            detach,
            stdout: stdout_task,
            stderr: stderr_task,
            guard,
        }
    }

    async fn wait_for_exit(
        &mut self,
        child: &mut ProcessGroupChild,
    ) -> std::io::Result<ExitStatus> {
        tokio::join!(self.stdout.wait(), self.stderr.wait());
        let status = child.wait().await?;
        self.guard.disarm();
        Ok(status)
    }

    fn take_captures(self) -> std::io::Result<(StreamCapture, StreamCapture)> {
        Ok((self.stdout.take_capture()?, self.stderr.take_capture()?))
    }

    async fn detach_all(
        mut self,
    ) -> (
        (Option<tokio::process::ChildStdout>, StreamCapture),
        (Option<tokio::process::ChildStderr>, StreamCapture),
    ) {
        self.detach.cancel();
        let res = tokio::join!(self.stdout.detach(), self.stderr.detach());
        self.guard.disarm();
        res
    }

    async fn drain_all(mut self) -> (StreamCapture, StreamCapture) {
        let res = tokio::join!(
            self.stdout.drain(DRAIN_TIMEOUT),
            self.stderr.drain(DRAIN_TIMEOUT),
        );
        self.guard.disarm();
        res
    }
}

enum CaptureStop<R> {
    Eof(StreamCapture),
    Detached { reader: R, captured: StreamCapture },
}

impl<R> CaptureStop<R> {
    fn into_capture(self) -> StreamCapture {
        match self {
            Self::Eof(capture)
            | Self::Detached {
                captured: capture, ..
            } => capture,
        }
    }

    fn into_detached(self) -> (Option<R>, StreamCapture) {
        match self {
            Self::Eof(capture) => (None, capture),
            Self::Detached { reader, captured } => (Some(reader), captured),
        }
    }
}

struct ReaderTask<R> {
    handle: Option<JoinHandle<std::io::Result<CaptureStop<R>>>>,
    output: Option<std::io::Result<CaptureStop<R>>>,
}

impl<R> ReaderTask<R> {
    fn new(handle: JoinHandle<std::io::Result<CaptureStop<R>>>) -> Self {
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

    fn take_capture(mut self) -> std::io::Result<StreamCapture> {
        self.output
            .take()
            .unwrap_or_else(|| Ok(CaptureStop::Eof(StreamCapture::default())))
            .map(CaptureStop::into_capture)
    }

    async fn detach(mut self) -> (Option<R>, StreamCapture) {
        if let Some(output) = self.output.take() {
            return match output {
                Ok(stop) => stop.into_detached(),
                Err(_) => (None, StreamCapture::default()),
            };
        }
        let Some(handle) = self.handle.take() else {
            return (None, StreamCapture::default());
        };
        match handle.await {
            Ok(Ok(stop)) => stop.into_detached(),
            Ok(Err(_)) | Err(_) => (None, StreamCapture::default()),
        }
    }

    async fn drain(mut self, timeout: Duration) -> StreamCapture {
        if let Some(output) = self.output.take() {
            return output.map(CaptureStop::into_capture).unwrap_or_default();
        }
        let Some(mut handle) = self.handle.take() else {
            return StreamCapture::default();
        };
        match tokio::time::timeout(timeout, &mut handle).await {
            Ok(Ok(Ok(stop))) => stop.into_capture(),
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
pub(crate) struct StreamCapture {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
    pub(crate) spill: Option<SpillFile>,
}

#[derive(Debug)]
pub(crate) struct SpillFile {
    path: TempPath,
    capped: bool,
}

impl SpillFile {
    pub(crate) fn path(&self) -> &Path {
        self.path.as_ref()
    }

    pub(crate) const fn is_capped(&self) -> bool {
        self.capped
    }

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
    reader_detach: CancellationToken,
) -> std::io::Result<CaptureStop<R>> {
    let mut head_buf = Vec::new();
    let mut tail_buf = VecDeque::new();
    let mut spill = SpillWriter::new(MAX_SPILL_BYTES);
    let mut total_seen: usize = 0;
    let mut chunk = vec![0u8; 8192];

    loop {
        let n = tokio::select! {
            biased;
            () = reader_detach.cancelled() => {
                let bytes = match mode {
                    CaptureMode::Head => head_buf,
                    CaptureMode::Tail => Vec::from(tail_buf),
                };
                return Ok(CaptureStop::Detached {
                    reader,
                    captured: StreamCapture {
                        bytes,
                        truncated: total_seen > MAX_OUTPUT_BYTES,
                        spill: spill.finish().await,
                    },
                });
            }
            res = reader.read(&mut chunk) => res?,
        };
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

    Ok(CaptureStop::Eof(StreamCapture {
        bytes,
        truncated: total_seen > MAX_OUTPUT_BYTES,
        spill: spill.finish().await,
    }))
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
    let sandbox_hint = match termination {
        Termination::Exited(code) if code != 0 => {
            sandbox.and_then(|runtime| runtime.bash_failure_hint(&stdout, &stderr))
        }
        _ => None,
    };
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

fn format_bounded_output(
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
mod tests;
