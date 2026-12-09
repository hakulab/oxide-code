//! Unix process-group lifecycle and cleanup helpers for non-interactive subprocesses.
//!
//! Spawning a subprocess in its own Unix process group (`process_group(0)`) ensures that timeouts,
//! cancellations, and dropped futures terminate the entire process tree (including grandchildren
//! that trap `SIGTERM`) without signaling the host's foreground terminal group.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

/// Grace period between `SIGTERM` and `SIGKILL` when terminating a process group.
pub const TERM_GRACE_PERIOD: Duration = Duration::from_millis(200);

/// A [`tokio::process::Child`] isolated in its own Unix process group (`pgid == child.id()`).
///
/// Dropping a [`ProcessGroupChild`] before it is reaped sends `SIGKILL` to `-pgid` before the
/// inner `Child` drops, keeping `pgid` pinned until after the signal is delivered.
#[derive(Debug)]
pub struct ProcessGroupChild {
    child: Child,
    pgid: Option<Pid>,
}

impl ProcessGroupChild {
    /// Configures `cmd` with `process_group(0)` and `kill_on_drop(true)`, spawns it, and records
    /// its process group ID.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.process_group(0).kill_on_drop(true);
        let child = cmd.spawn()?;
        let pgid = child
            .id()
            .and_then(|raw| i32::try_from(raw).ok())
            .and_then(Pid::from_raw);
        Ok(Self { child, pgid })
    }

    /// Returns the OS-assigned process identifier of the child, if it has not yet been reaped.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Returns the armed process group ID, or `None` once the child has been reaped or terminated.
    #[must_use]
    pub const fn pgid(&self) -> Option<Pid> {
        self.pgid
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
        self.pgid = None;
        Ok(status)
    }

    /// Terminates the entire process group with `SIGTERM`, waits [`TERM_GRACE_PERIOD`], then
    /// escalates to `SIGKILL` and reaps the direct child.
    ///
    /// Keeps `self.pgid` armed across the grace-period sleep so dropping this future mid-flight
    /// still sends `SIGKILL` to `-pgid` in [`Drop`] before the inner `Child` is reaped.
    pub async fn terminate(&mut self) {
        let Some(pgid) = self.pgid else {
            return;
        };

        // Keep `child` un-reaped until after `SIGKILL` so the kernel pins `pgid` and never
        // recycles it to an unrelated process, and so grandchildren trapping `SIGTERM` are killed.
        _ = kill_process_group(pgid, Signal::TERM);
        tokio::time::sleep(TERM_GRACE_PERIOD).await;

        self.pgid = None;
        _ = kill_process_group(pgid, Signal::KILL);
        _ = self.child.start_kill();
        _ = tokio::time::timeout(TERM_GRACE_PERIOD, self.child.wait()).await;
    }
}

impl Drop for ProcessGroupChild {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            _ = kill_process_group(pgid, Signal::KILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use indoc::formatdoc;
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    use tempfile::tempdir;
    use tokio::process::Command;

    use super::{ProcessGroupChild, TERM_GRACE_PERIOD};

    async fn wait_for_pid_file(path: &Path) -> Pid {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(raw) = fs::read_to_string(path)
                && let Ok(pid) = raw.trim().parse::<i32>()
                && let Some(pid) = Pid::from_raw(pid)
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

    async fn assert_process_exits(pid: Pid, context: &str) {
        for _ in 0..40 {
            if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{context}: process {} still alive", pid.as_raw_nonzero());
    }

    #[tokio::test]
    async fn terminate_kills_normal_and_sigterm_ignoring_grandchildren() {
        let dir = tempdir().expect("tempdir");
        let normal_pid_file = dir.path().join("normal.pid");
        let trapped_pid_file = dir.path().join("trapped.pid");

        let script = formatdoc! {"
            sleep 30 &
            echo $! > '{}'
            sh -c \"trap '' TERM; echo \\$\\$ > '{}'; sleep 30\" &
            wait",
            normal_pid_file.display(),
            trapped_pid_file.display(),
        };

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        assert!(child.id().is_some());
        assert!(child.pgid().is_some());

        let normal_pid = wait_for_pid_file(&normal_pid_file).await;
        let trapped_pid = wait_for_pid_file(&trapped_pid_file).await;

        child.terminate().await;
        assert_eq!(child.pgid(), None);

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

        let script = formatdoc! {"
            sleep 30 &
            echo $! > '{}'
            wait",
            pid_file.display(),
        };

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let grandchild = wait_for_pid_file(&pid_file).await;

        drop(child);

        assert_process_exits(grandchild, "dropping child should SIGKILL process group").await;
    }

    #[tokio::test]
    async fn terminate_after_wait_is_fast_noop() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
        let status = child.wait().await.expect("wait child");
        assert!(status.success());
        assert_eq!(child.pgid(), None);

        let started = Instant::now();
        child.terminate().await;
        assert!(
            started.elapsed() < TERM_GRACE_PERIOD,
            "terminate after wait should not sleep for the grace period"
        );
    }
}
