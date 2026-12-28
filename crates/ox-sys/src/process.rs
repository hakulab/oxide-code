//! Shared Unix process-group lifecycle and cleanup helpers for non-interactive subprocesses.
//!
//! Spawning a subprocess in its own Unix process group (`process_group(0)`) ensures that timeouts,
//! cancellations, and dropped futures terminate the entire process tree (including grandchildren
//! that trap `SIGTERM`) without signaling the host's foreground terminal group.

use std::ffi::OsStr;
use std::io::{self, ErrorKind};
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

/// Grace period between `SIGTERM` and `SIGKILL` when terminating a process group.
pub const TERM_GRACE_PERIOD: Duration = Duration::from_millis(500);

/// Returns whether a process with raw Unix identifier `pid` currently exists.
///
/// Returns `true` when `kill(pid, 0)` succeeds or fails with [`Errno::PERM`] (owned by another
/// user), and `false` for invalid PIDs (`0` or `> i32::MAX`) or [`Errno::SRCH`].
#[must_use]
pub fn is_pid_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    matches!(test_kill_process(pid), Ok(()) | Err(Errno::PERM))
}

/// Sends `SIGTERM` to process `pid`, returning `true` when the signal was delivered.
///
/// Returns `false` for invalid PIDs (`0` or `> i32::MAX`) or when `kill(pid, SIGTERM)` fails.
#[must_use]
pub fn send_sigterm(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    kill_process(pid, Signal::TERM).is_ok()
}

/// Default grace period test teardown helpers wait for a subprocess to exit cleanly before
/// escalating to a forced kill.
#[cfg(any(test, feature = "test-support"))]
pub const TEST_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Waits for a subprocess to exit gracefully before invoking `force_kill`.
///
/// When `try_wait(target)` already reports exit, returns immediately without signaling or sleeping.
/// Otherwise optionally sends `SIGTERM` to `pid` when `send_term` is `true`, polls
/// `try_wait(target)` until `grace` elapses, and calls `force_kill(target)` only if the process is
/// still running.
#[cfg(any(test, feature = "test-support"))]
pub fn graceful_terminate_blocking<T: ?Sized>(
    target: &mut T,
    pid: Option<u32>,
    send_term: bool,
    grace: Duration,
    mut try_wait: impl FnMut(&mut T) -> bool,
    mut force_kill: impl FnMut(&mut T),
) {
    if try_wait(target) {
        return;
    }
    if send_term && let Some(pid) = pid {
        _ = send_sigterm(pid);
    }
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if try_wait(target) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if try_wait(target) {
        return;
    }
    force_kill(target);
}

/// A [`tokio::process::Child`] wrapper for stdio subprocesses in tests that shuts down gracefully
/// on drop by closing stdin (EOF) and waiting up to [`TEST_SHUTDOWN_GRACE`] before `SIGKILL`.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct GracefulStdioChild(Child);

#[cfg(any(test, feature = "test-support"))]
impl GracefulStdioChild {
    /// Forces `cmd.kill_on_drop(false)` and spawns `cmd`.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.kill_on_drop(false);
        cmd.spawn().map(Self)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::Deref for GracefulStdioChild {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::DerefMut for GracefulStdioChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for GracefulStdioChild {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let pid = self.0.id();
        // Omit `SIGTERM` because stdio subprocesses flush coverage data and exit cleanly on stdin
        // EOF, whereas an unhandled `SIGTERM` terminates immediately without flushing `.profraw`.
        graceful_terminate_blocking(
            &mut self.0,
            pid,
            false,
            TEST_SHUTDOWN_GRACE,
            |child| matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
            |child| {
                _ = child.start_kill();
                let reap_deadline = std::time::Instant::now() + Duration::from_millis(200);
                while std::time::Instant::now() < reap_deadline {
                    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            },
        );
    }
}

/// Returns the shell fixture that records normal or SIGTERM-ignoring child PIDs.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn grandchild_script() -> std::path::PathBuf {
    fixture_script("spawn_grandchild.sh")
}

#[cfg(any(test, feature = "test-support"))]
fn fixture_script(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Polls `path` until it contains a newline-terminated non-zero Unix PID, failing after 5 seconds.
#[cfg(any(test, feature = "test-support"))]
pub async fn wait_for_pid_file(path: &std::path::Path) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && raw.ends_with('\n')
            && let Ok(pid) = raw.trim().parse::<u32>()
            && pid > 0
            && i32::try_from(pid).is_ok()
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Polls until process `pid` no longer exists, panicking with `context` if it stays alive beyond
/// `TERM_GRACE_PERIOD + 500 ms`.
#[cfg(any(test, feature = "test-support"))]
pub async fn assert_process_exits(pid: u32, context: &str) {
    let deadline = tokio::time::Instant::now() + TERM_GRACE_PERIOD + Duration::from_millis(500);
    loop {
        if !is_pid_alive(pid) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{context}: process {pid} still alive"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Outcome of awaiting a [`ProcessGroupChild`] with optional timeout and cancellation.
#[derive(Debug)]
pub enum ProcessOutput {
    /// The child exited normally or via a signal before any timeout or cancellation.
    Completed(Output),
    /// The configured timeout elapsed and the process group was terminated.
    TimedOut,
    /// The cancellation token fired and the process group was terminated.
    Cancelled,
}

/// Drop guard that sends `SIGKILL` to a Unix process group unless disarmed.
///
/// Ensure this guard drops before the owning child handle so `-pgid` is signaled while the child
/// is still un-reaped and its process group ID cannot be recycled. Declare this guard after the
/// child handle as a local variable, or before the child field in a struct.
#[derive(Debug)]
struct ProcessGroupGuard {
    pgid: Option<Pid>,
}

impl ProcessGroupGuard {
    /// Creates a guard targeting the process group equal to `raw` (as returned by `Child::id`).
    #[must_use]
    fn from_raw_pid(raw: u32) -> Self {
        let pgid = i32::try_from(raw).ok().and_then(Pid::from_raw);
        Self { pgid }
    }

    /// Returns the armed process group ID, if any.
    #[must_use]
    const fn pgid(&self) -> Option<Pid> {
        self.pgid
    }

    /// Disarms the guard after the child has been reaped so `Drop` will not signal a recycled
    /// process group ID.
    const fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            _ = kill_process_group(pgid, Signal::KILL);
        }
    }
}

/// A [`tokio::process::Child`] isolated in its own Unix process group (`pgid == child.id()`).
///
/// Dropping a [`ProcessGroupChild`] before it is reaped sends `SIGKILL` to `-pgid` before the
/// inner `Child` drops, keeping `pgid` pinned until after the signal is delivered.
#[derive(Debug)]
pub struct ProcessGroupChild {
    // Declared before `child` so `Drop` signals `-pgid` while `child` is still un-reaped.
    guard: ProcessGroupGuard,
    child: Child,
}

impl ProcessGroupChild {
    /// Configures `cmd` with `process_group(0)` and `kill_on_drop(true)`, spawns it, and records
    /// its process group ID.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.process_group(0).kill_on_drop(true);
        let child = cmd.spawn()?;
        let guard = child.id().map_or(
            ProcessGroupGuard { pgid: None },
            ProcessGroupGuard::from_raw_pid,
        );
        Ok(Self { guard, child })
    }

    /// Returns the OS-assigned process identifier of the child, if it has not yet been reaped.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Takes ownership of the child's piped standard input handle, if present.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Takes ownership of the child's piped standard output handle, if present.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes ownership of the child's piped standard error handle, if present.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Waits for the child to exit and disarms the process-group guard immediately after reaping.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.guard.disarm();
        Ok(status)
    }

    /// Terminates the entire process group with `SIGTERM`, waits [`TERM_GRACE_PERIOD`], then
    /// escalates to `SIGKILL` and reaps the direct child.
    ///
    /// Keeps the guard armed across the grace-period sleep so dropping this future mid-flight
    /// still sends `SIGKILL` to `-pgid` in [`Drop`] before the inner `Child` is reaped.
    pub async fn terminate(&mut self) {
        let Some(pgid) = self.guard.pgid() else {
            return;
        };

        // Keep `child` un-reaped until after `SIGKILL` so the kernel pins `pgid` and never
        // recycles it to an unrelated process, and so grandchildren trapping `SIGTERM` are killed.
        _ = kill_process_group(pgid, Signal::TERM);
        tokio::time::sleep(TERM_GRACE_PERIOD).await;

        self.guard.disarm();
        _ = kill_process_group(pgid, Signal::KILL);
        _ = self.child.start_kill();
        _ = tokio::time::timeout(TERM_GRACE_PERIOD, self.child.wait()).await;
    }

    /// Drives optional stdin writing and stdout / stderr draining to completion, bounded by an
    /// optional `timeout` and `cancel` token.
    ///
    /// On timeout or cancellation, terminates the entire process group via [`Self::terminate`]
    /// before returning.
    pub async fn wait_with_output(
        &mut self,
        stdin_bytes: Option<&[u8]>,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> io::Result<ProcessOutput> {
        self.wait_with_output_limit(stdin_bytes, timeout, cancel, None)
            .await
    }

    /// Drives optional stdin writing and stdout / stderr draining to completion while retaining at
    /// most `max_stream_bytes` per stream and draining any remaining output to EOF.
    ///
    /// On timeout or cancellation, terminates the entire process group via [`Self::terminate`]
    /// before returning.
    pub async fn wait_with_bounded_output(
        &mut self,
        stdin_bytes: Option<&[u8]>,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
        max_stream_bytes: usize,
    ) -> io::Result<ProcessOutput> {
        self.wait_with_output_limit(stdin_bytes, timeout, cancel, Some(max_stream_bytes))
            .await
    }

    async fn wait_with_output_limit(
        &mut self,
        stdin_bytes: Option<&[u8]>,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
        max_stream_bytes: Option<usize>,
    ) -> io::Result<ProcessOutput> {
        let stdin = self.take_stdin();
        let stdout = self.take_stdout();
        let stderr = self.take_stderr();

        let outcome = tokio::select! {
            biased;
            () = async {
                if let Some(token) = cancel {
                    token.cancelled().await;
                }
            }, if cancel.is_some() => SelectOutcome::Cancelled,
            () = async {
                if let Some(limit) = timeout {
                    tokio::time::sleep(limit).await;
                }
            }, if timeout.is_some() => SelectOutcome::TimedOut,
            result = async {
                let (stdin_res, stdout_res, stderr_res) = tokio::join!(
                    write_stdin(stdin, stdin_bytes),
                    read_pipe_capped(stdout, max_stream_bytes),
                    read_pipe_capped(stderr, max_stream_bytes),
                );
                stdin_res?;
                let stdout = stdout_res?;
                let stderr = stderr_res?;
                let status = self.wait().await?;
                Ok(Output {
                    status,
                    stdout,
                    stderr,
                })
            } => SelectOutcome::Completed(result),
        };

        match outcome {
            SelectOutcome::Completed(result) => result.map(ProcessOutput::Completed),

            SelectOutcome::TimedOut => {
                self.terminate().await;
                Ok(ProcessOutput::TimedOut)
            }

            SelectOutcome::Cancelled => {
                self.terminate().await;
                Ok(ProcessOutput::Cancelled)
            }
        }
    }
}

enum SelectOutcome {
    Completed(io::Result<Output>),
    TimedOut,
    Cancelled,
}

async fn write_stdin(stdin: Option<ChildStdin>, bytes: Option<&[u8]>) -> io::Result<()> {
    if let (Some(mut stdin), Some(bytes)) = (stdin, bytes) {
        if let Err(err) = stdin.write_all(bytes).await
            && err.kind() != ErrorKind::BrokenPipe
        {
            return Err(err);
        }
        drop(stdin);
    }
    Ok(())
}

async fn read_pipe_capped<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    max_bytes: Option<usize>,
) -> io::Result<Vec<u8>> {
    let Some(mut pipe) = pipe else {
        return Ok(Vec::new());
    };
    let mut buf = Vec::new();
    if let Some(limit) = max_bytes {
        let mut limited = (&mut pipe).take(u64::try_from(limit).unwrap_or(u64::MAX));
        _ = limited.read_to_end(&mut buf).await?;
        _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    } else {
        _ = pipe.read_to_end(&mut buf).await?;
    }
    Ok(buf)
}

/// Default time to wait for a platform launcher (`open` / `xdg-open`) to exit before detaching.
const DEFAULT_LAUNCHER_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

/// Returns the platform browser / default-viewer launcher binary name (`open` on macOS,
/// `xdg-open` elsewhere).
#[cfg(target_os = "macos")]
#[must_use]
pub const fn platform_open_program() -> &'static str {
    "open"
}

/// Returns the platform browser / default-viewer launcher binary name (`open` on macOS,
/// `xdg-open` elsewhere).
#[cfg(not(target_os = "macos"))]
#[must_use]
pub const fn platform_open_program() -> &'static str {
    "xdg-open"
}

/// Launches `target` in the platform browser or default viewer and waits up to
/// [`DEFAULT_LAUNCHER_WAIT_TIMEOUT`] for fast launcher errors before detaching a background reaper.
pub async fn open_in_browser(target: impl AsRef<OsStr>) -> io::Result<()> {
    open_with_program(
        platform_open_program(),
        target.as_ref(),
        DEFAULT_LAUNCHER_WAIT_TIMEOUT,
    )
    .await
}

async fn open_with_program(
    program: &str,
    target: &OsStr,
    wait_timeout: Duration,
) -> io::Result<()> {
    let mut child = spawn_detached(program, target)?;

    match tokio::time::timeout(wait_timeout, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(io::Error::other(format!(
            "{program} exited with status {status}"
        ))),
        Ok(Err(err)) => Err(err),
        Err(_elapsed) => {
            reap_in_background(&tokio::runtime::Handle::current(), child);
            Ok(())
        }
    }
}

fn spawn_detached(program: &str, target: &OsStr) -> io::Result<Child> {
    Command::new(program)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()
}

fn reap_in_background(handle: &tokio::runtime::Handle, mut child: Child) {
    _ = handle.spawn(async move {
        _ = child.wait().await;
    });
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use tempfile::tempdir;
    use tokio::process::Command;
    use tokio_util::sync::CancellationToken;

    use super::{
        DEFAULT_LAUNCHER_WAIT_TIMEOUT, GracefulStdioChild, ProcessGroupChild, ProcessGroupGuard,
        ProcessOutput, TERM_GRACE_PERIOD, assert_process_exits, fixture_script,
        graceful_terminate_blocking, grandchild_script, is_pid_alive, open_with_program,
        send_sigterm, wait_for_pid_file,
    };

    #[tokio::test]
    async fn is_pid_alive_tracks_current_invalid_and_exited_processes() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(u32::MAX));

        let mut cmd = Command::new("true");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let status = child.wait().await.expect("wait child");
        assert!(status.success());
        assert!(!is_pid_alive(child_pid));
    }

    #[tokio::test]
    async fn send_sigterm_handles_invalid_running_and_exited_processes() {
        assert!(!send_sigterm(0));
        assert!(!send_sigterm(u32::MAX));

        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn sleep");
        let pid = child.id().expect("sleep pid");

        assert!(send_sigterm(pid));
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("sleep should exit on SIGTERM")
            .expect("wait sleep");
        assert!(!status.success());
        assert!(!send_sigterm(pid));
    }

    #[test]
    fn graceful_terminate_blocking_handles_already_exited_sigterm_and_escalation() {
        // 1. Already exited is a fast no-op that never calls `force_kill`.
        let mut force_called = false;
        let started = Instant::now();
        graceful_terminate_blocking(
            &mut (),
            Some(999_999),
            false,
            Duration::from_secs(5),
            |()| true,
            |()| force_called = true,
        );
        assert!(!force_called);
        assert!(started.elapsed() < Duration::from_millis(200));

        // 2. Normal child exits on `SIGTERM` without escalating to `force_kill`.
        let mut normal = std::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn normal sleep");
        let normal_pid = normal.id();
        let mut normal_forced = false;
        graceful_terminate_blocking(
            &mut normal,
            Some(normal_pid),
            true,
            Duration::from_secs(2),
            |child| matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
            |child| {
                normal_forced = true;
                _ = child.kill();
                _ = child.wait();
            },
        );
        assert!(
            !normal_forced,
            "normal sleep should exit on SIGTERM without force_kill"
        );

        // 3. Process trapping `SIGTERM` escalates to `force_kill` after the grace window.
        let mut trapped = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; printf 'ready\\n'; sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn trapped sh");
        let mut ready = [0_u8; 6];
        std::io::Read::read_exact(
            &mut trapped.stdout.take().expect("trapped stdout"),
            &mut ready,
        )
        .expect("wait for trap setup");
        let trapped_pid = trapped.id();
        let mut trapped_forced = false;
        graceful_terminate_blocking(
            &mut trapped,
            Some(trapped_pid),
            true,
            Duration::from_millis(60),
            |child| matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
            |child| {
                trapped_forced = true;
                _ = child.kill();
                _ = child.wait();
            },
        );
        assert!(
            trapped_forced,
            "SIGTERM-trapping process must escalate to force_kill"
        );
    }

    #[tokio::test]
    async fn graceful_stdio_child_closes_stdin_and_waits_for_clean_exit_on_drop() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("clean-eof.marker");

        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf 'ready\\n'; cat >/dev/null; sleep 0.05; touch \"$1\"",
            "sh",
        ])
        .arg(&marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = GracefulStdioChild::spawn(&mut cmd).expect("spawn stdio child");
        let child_pid = child.id().expect("child pid");

        let mut stdout = child.stdout.take().expect("stdout");
        let mut ready = [0_u8; 6];
        tokio::io::AsyncReadExt::read_exact(&mut stdout, &mut ready)
            .await
            .expect("wait for child ready");

        drop(child);

        assert!(
            marker.exists(),
            "dropping GracefulStdioChild should close stdin and let child finish cleanly"
        );
        assert!(
            !is_pid_alive(child_pid),
            "child PID {child_pid} should be reaped after GracefulStdioChild drop"
        );
    }

    #[tokio::test]
    async fn process_group_guard_kills_on_drop_and_skips_when_disarmed() {
        let dir = tempdir().expect("tempdir");

        let armed_pid_file = dir.path().join("armed.pid");
        let mut armed_cmd = Command::new("sh");
        armed_cmd
            .arg(grandchild_script())
            .arg(&armed_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);

        let mut armed_child = armed_cmd.spawn().expect("spawn armed child");
        let armed_guard = ProcessGroupGuard::from_raw_pid(armed_child.id().expect("child id"));
        let armed_grandchild = wait_for_pid_file(&armed_pid_file).await;

        drop(armed_guard);
        assert_process_exits(
            armed_grandchild,
            "dropping armed ProcessGroupGuard should SIGKILL process group",
        )
        .await;
        _ = armed_child.wait().await;

        let disarmed_pid_file = dir.path().join("disarmed.pid");
        let mut disarmed_cmd = Command::new("sh");
        disarmed_cmd
            .arg(grandchild_script())
            .arg(&disarmed_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);

        let mut disarmed_child = disarmed_cmd.spawn().expect("spawn disarmed child");
        let disarmed_raw = disarmed_child.id().expect("child id");
        let mut disarmed_guard = ProcessGroupGuard::from_raw_pid(disarmed_raw);
        let disarmed_grandchild = wait_for_pid_file(&disarmed_pid_file).await;

        disarmed_guard.disarm();
        drop(disarmed_guard);
        assert!(
            is_pid_alive(disarmed_grandchild),
            "dropping disarmed ProcessGroupGuard must not signal process group"
        );

        drop(ProcessGroupGuard::from_raw_pid(disarmed_raw));
        assert_process_exits(disarmed_grandchild, "cleanup guard should kill grandchild").await;
        _ = disarmed_child.wait().await;
    }

    #[tokio::test]
    async fn terminate_kills_normal_and_sigterm_ignoring_grandchildren() {
        let dir = tempdir().expect("tempdir");
        let normal_pid_file = dir.path().join("normal.pid");
        let trapped_pid_file = dir.path().join("trapped.pid");

        let mut cmd = Command::new("sh");
        cmd.arg(grandchild_script())
            .arg(&normal_pid_file)
            .arg("--trapped")
            .arg(&trapped_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        assert!(child.id().is_some());

        let normal_pid = wait_for_pid_file(&normal_pid_file).await;
        let trapped_pid = wait_for_pid_file(&trapped_pid_file).await;

        child.terminate().await;

        assert_process_exits(normal_pid, "normal grandchild should be killed").await;
        assert_process_exits(
            trapped_pid,
            "SIGTERM-ignoring grandchild should be killed by SIGKILL escalation",
        )
        .await;
    }

    #[tokio::test]
    async fn drop_mid_flight_kills_grandchild() {
        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("drop.pid");

        let mut cmd = Command::new("sh");
        cmd.arg(grandchild_script())
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let grandchild = wait_for_pid_file(&pid_file).await;

        drop(child);

        assert_process_exits(grandchild, "dropping child should SIGKILL process group").await;
    }

    #[tokio::test]
    async fn dropping_terminate_mid_grace_period_kills_grandchild() {
        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("mid_grace.pid");

        let mut cmd = Command::new("sh");
        cmd.arg(grandchild_script())
            .arg("--trapped")
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let grandchild = wait_for_pid_file(&pid_file).await;

        {
            let mut term = Box::pin(child.terminate());
            tokio::select! {
                () = &mut term => panic!("terminate finished before grace period elapsed"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
        drop(child);

        assert_process_exits(
            grandchild,
            "dropping child after cancelled terminate() should SIGKILL grandchild",
        )
        .await;
    }

    #[tokio::test]
    async fn terminate_after_wait_is_fast_noop() {
        let mut cmd = Command::new("true");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let status = child.wait().await.expect("wait child");
        assert!(status.success());

        let started = Instant::now();
        child.terminate().await;
        assert!(
            started.elapsed() < TERM_GRACE_PERIOD,
            "terminate after wait should not sleep for the grace period"
        );
    }

    #[tokio::test]
    async fn wait_with_output_completes_and_handles_broken_pipe() {
        let mut echo_cmd = Command::new("sh");
        echo_cmd
            .arg(fixture_script("process_io.sh"))
            .arg("echo")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut echo_child = ProcessGroupChild::spawn(&mut echo_cmd).expect("spawn echo");
        let outcome = echo_child
            .wait_with_output(Some(b"hello-stdin"), Some(Duration::from_secs(5)), None)
            .await
            .expect("wait_with_output");
        let ProcessOutput::Completed(output) = outcome else {
            panic!("expected Completed, got {outcome:?}");
        };
        assert!(output.status.success());
        assert_eq!(output.stdout, b"hello-stdin");
        assert_eq!(output.stderr, b"err-msg");

        let mut early_exit_cmd = Command::new("sh");
        early_exit_cmd
            .arg(fixture_script("process_io.sh"))
            .arg("close_stdin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let payload = vec![b'x'; 256 * 1024];
        let mut early_child = ProcessGroupChild::spawn(&mut early_exit_cmd).expect("spawn early");
        let early_outcome = early_child
            .wait_with_output(Some(&payload), Some(Duration::from_secs(5)), None)
            .await
            .expect("BrokenPipe on stdin should be ignored");
        let ProcessOutput::Completed(early_output) = early_outcome else {
            panic!("expected Completed, got {early_outcome:?}");
        };
        assert!(early_output.status.success());
        assert_eq!(early_output.stdout, b"done");
    }

    #[tokio::test]
    async fn wait_with_output_timeout_and_cancel_kill_grandchildren() {
        let dir = tempdir().expect("tempdir");

        let timeout_pid_file = dir.path().join("timeout.pid");
        let mut timeout_cmd = Command::new("sh");
        timeout_cmd
            .arg(grandchild_script())
            .arg(&timeout_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut timeout_child = ProcessGroupChild::spawn(&mut timeout_cmd).expect("spawn timeout");
        let timeout_grandchild = wait_for_pid_file(&timeout_pid_file).await;

        let outcome = timeout_child
            .wait_with_output(None, Some(Duration::from_millis(50)), None)
            .await
            .expect("timeout wait_with_output");
        assert!(matches!(outcome, ProcessOutput::TimedOut));
        assert_process_exits(timeout_grandchild, "timeout should kill grandchild").await;

        let cancel_pid_file = dir.path().join("cancel.pid");
        let mut cancel_cmd = Command::new("sh");
        cancel_cmd
            .arg(grandchild_script())
            .arg(&cancel_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut cancel_child = ProcessGroupChild::spawn(&mut cancel_cmd).expect("spawn cancel");
        let cancel_grandchild = wait_for_pid_file(&cancel_pid_file).await;

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_trigger.cancel();
        });

        let outcome = cancel_child
            .wait_with_output(None, None, Some(&cancel))
            .await
            .expect("cancel wait_with_output");
        trigger.await.expect("trigger task");
        assert!(matches!(outcome, ProcessOutput::Cancelled));
        assert_process_exits(cancel_grandchild, "cancellation should kill grandchild").await;
    }

    #[tokio::test]
    async fn wait_with_bounded_output_caps_streams_and_drains_remaining_output() {
        let mut cmd = Command::new("sh");
        cmd.arg(fixture_script("process_io.sh"))
            .arg("large_stdout")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn bounded child");

        let outcome = child
            .wait_with_bounded_output(None, Some(Duration::from_secs(5)), None, 1024)
            .await
            .expect("wait_with_bounded_output");
        let ProcessOutput::Completed(output) = outcome else {
            panic!("expected completed bounded output, got {outcome:?}");
        };
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 1024);
        assert!(output.stdout.iter().all(|&b| b == b'x'));
        assert_eq!(output.stderr, b"eeeeeeeeeeeeeeee");
    }

    #[tokio::test]
    async fn open_with_program_handles_success_failure_missing_binary_and_timeout_detach() {
        open_with_program(
            "true",
            OsStr::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect("true should succeed");

        let err = open_with_program(
            "false",
            OsStr::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect_err("false should report non-zero exit");
        assert!(err.to_string().contains("exited with status"));

        let missing = open_with_program(
            "ox-nonexistent-report-launcher-binary",
            OsStr::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect_err("missing binary should fail to spawn");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        let started = Instant::now();
        open_with_program("sleep", OsStr::new("0.5"), Duration::from_millis(10))
            .await
            .expect("slow launcher should detach cleanly on timeout");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "timeout detach should return promptly without waiting for child exit"
        );
    }
}
