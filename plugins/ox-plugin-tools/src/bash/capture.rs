//! Foreground stream capture, reader task lifecycle, and spill-to-file support.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use ox_sys::process::ProcessGroupChild;
use tempfile::TempPath;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{BoundedLogWriter, MAX_OUTPUT_BYTES};

pub(crate) const MAX_SPILL_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub(crate) struct StreamCapture {
    pub(crate) bytes: Vec<u8>,
    pub(super) truncated: bool,
    pub(crate) spill: Option<SpillFile>,
}

#[derive(Debug)]
pub(crate) struct SpillFile {
    pub(super) path: TempPath,
    pub(super) capped: bool,
}

impl SpillFile {
    pub(crate) fn path(&self) -> &Path {
        self.path.as_ref()
    }

    pub(crate) const fn is_capped(&self) -> bool {
        self.capped
    }

    pub(super) fn keep(self) -> Option<SpillResult> {
        let path = self.path.keep().ok()?;
        Some(SpillResult {
            path,
            capped: self.capped,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct SpillResult {
    pub(super) path: PathBuf,
    pub(super) capped: bool,
}

pub(super) struct ForegroundReaders {
    detach: CancellationToken,
    stdout: ReaderTask<ChildStdout>,
    stderr: ReaderTask<ChildStderr>,
    guard: AbortReadersGuard,
}

impl ForegroundReaders {
    pub(super) fn spawn(child: &mut ProcessGroupChild) -> Self {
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

    pub(super) async fn wait_for_exit(
        &mut self,
        child: &mut ProcessGroupChild,
    ) -> std::io::Result<ExitStatus> {
        tokio::join!(self.stdout.wait(), self.stderr.wait());
        let status = child.wait().await?;
        self.guard.disarm();
        Ok(status)
    }

    pub(super) fn take_captures(self) -> std::io::Result<(StreamCapture, StreamCapture)> {
        Ok((self.stdout.take_capture()?, self.stderr.take_capture()?))
    }

    pub(super) async fn detach_all(
        mut self,
    ) -> (
        (Option<ChildStdout>, StreamCapture),
        (Option<ChildStderr>, StreamCapture),
    ) {
        self.detach.cancel();
        let res = tokio::join!(self.stdout.detach(), self.stderr.detach());
        self.guard.disarm();
        res
    }

    pub(super) async fn drain_all(mut self) -> (StreamCapture, StreamCapture) {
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

pub(super) struct AbortReadersGuard {
    stdout_abort: Option<AbortHandle>,
    stderr_abort: Option<AbortHandle>,
}

impl AbortReadersGuard {
    pub(super) fn new(stdout_abort: AbortHandle, stderr_abort: AbortHandle) -> Self {
        Self {
            stdout_abort: Some(stdout_abort),
            stderr_abort: Some(stderr_abort),
        }
    }

    pub(super) fn disarm(&mut self) {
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
                // Retain one byte past MAX_OUTPUT_BYTES so format_bounded_output
                // detects truncation.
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
