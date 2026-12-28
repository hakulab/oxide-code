//! Offline real-PTY smoke test for the interactive `ox chat` TUI.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::fs;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use indoc::formatdoc;
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use crate::common::{
    DaemonCleanupGuard, TEST_SHUTDOWN_GRACE, anthropic_text_sse, graceful_terminate_blocking,
    isolated_env_removals, isolated_ox_cmd, isolated_path, ox_bin, prepare_xdg_sandbox,
    run_blocking_output, sse_response, write_mock_config,
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PTY_COLS: u16 = 120;
const PTY_ROWS: u16 = 100;
const END_SYNC_UPDATE: &[u8] = b"\x1b[?2026l";
const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

#[test]
fn chat_tui_real_pty_smoke() {
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = create_dir(tmp.path(), "workdir");
    let config_path = write_mock_config(tmp.path(), "anthropic", "http://127.0.0.1:1", "");
    let cmd = build_chat_command(tmp.path(), &workdir, &config_path, &["--trust"]);

    let mut pty = PtySession::spawn(cmd, PTY_COLS, PTY_ROWS);

    pty.wait_for("Ask anything...", WAIT_TIMEOUT);
    let after_ready = pty.wait_for("/help", WAIT_TIMEOUT);
    pty.wait_for_frame_since(after_ready, WAIT_TIMEOUT);

    pty.send(b"/help\r");
    pty.wait_for("Type to filter...", WAIT_TIMEOUT);
    let after_help_source = pty.wait_for("Source: built-in", WAIT_TIMEOUT);
    let after_help = pty.wait_for_frame_since(after_help_source, WAIT_TIMEOUT);

    pty.send(b"\x1b");
    let after_help_dismiss = pty.wait_for_frame_since(after_help, WAIT_TIMEOUT);

    pty.send(b"/context");
    pty.wait_for_since(after_help_dismiss, "/context", WAIT_TIMEOUT);
    pty.send(b"\r");
    pty.wait_for("Context Breakdown", WAIT_TIMEOUT);
    pty.wait_for("Total used", WAIT_TIMEOUT);
    let after_free = pty.wait_for("Free space", WAIT_TIMEOUT);
    let after_context = pty.wait_for_frame_since(after_free, WAIT_TIMEOUT);

    pty.send(b"\x1b");
    // `SHOW_CURSOR` is emitted only when `Overlay::Info` closes and focus
    // returns to the composer, whereas background ticks can end a frame first.
    let after_cursor_shown = pty.wait_for_bytes_since(after_context, SHOW_CURSOR, WAIT_TIMEOUT);
    let after_dismiss = pty.wait_for_frame_since(after_cursor_shown, WAIT_TIMEOUT);

    pty.send(b"/quit");
    pty.wait_for_since(after_dismiss, "/quit", WAIT_TIMEOUT);
    pty.send(b"\r");
    let status = pty.wait_exit(WAIT_TIMEOUT);

    let raw = pty.raw_output();
    let stripped = strip_ansi(&raw);

    assert!(
        status.success(),
        "ox chat exited with {status:?}\n--- stripped output ---\n{stripped}"
    );
    assert!(
        !stripped.contains("panicked at"),
        "unexpected panic in TUI output:\n{stripped}"
    );
    assert!(
        !stripped.contains("Error:"),
        "unexpected error in TUI output:\n{stripped}"
    );
    assert!(
        contains_bytes(&raw, b"\x1b[?1049h"),
        "expected alternate screen enter sequence (ESC[?1049h) in raw PTY output"
    );
    assert!(
        contains_bytes(&raw, b"\x1b[?1049l"),
        "expected alternate screen leave sequence (ESC[?1049l) in raw PTY output"
    );
}

#[test]
fn chat_tui_trust_modal_real_pty() {
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = create_dir(tmp.path(), "workdir");
    fs::write(workdir.join("AGENTS.md"), "# project instructions\n").expect("write AGENTS.md");
    let config_path = write_mock_config(tmp.path(), "anthropic", "http://127.0.0.1:1", "");
    let trusted_toml = tmp.path().join("xdg_state").join("ox").join("trusted.toml");
    let trusted_toml_display = trusted_toml.display();

    // 1. Quit exits cleanly without creating trusted.toml.
    let mut quit_pty = PtySession::spawn(
        build_chat_command(tmp.path(), &workdir, &config_path, &["--no-daemon"]),
        PTY_COLS,
        PTY_ROWS,
    );
    quit_pty.wait_for("Workspace Trust", WAIT_TIMEOUT);
    quit_pty.wait_for("AGENTS.md", WAIT_TIMEOUT);
    quit_pty.send(b"q");
    let status = quit_pty.wait_exit(WAIT_TIMEOUT);
    let stripped = strip_ansi(&quit_pty.raw_output());
    assert!(status.success(), "quit exited with {status:?}\n{stripped}");
    assert!(
        !trusted_toml.exists(),
        "Quit must not create trusted.toml at {trusted_toml_display}"
    );

    // 2. Default Enter selects "Continue untrusted" (fail-closed) and enters chat without saving.
    let mut untrusted_pty = PtySession::spawn(
        build_chat_command(tmp.path(), &workdir, &config_path, &["--no-daemon"]),
        PTY_COLS,
        PTY_ROWS,
    );
    untrusted_pty.wait_for("Workspace Trust", WAIT_TIMEOUT);
    untrusted_pty.wait_for("Continue untrusted", WAIT_TIMEOUT);
    untrusted_pty.send(b"\r");
    let ready = untrusted_pty.wait_for("Ask anything...", WAIT_TIMEOUT);
    let ready_frame = untrusted_pty.wait_for_frame_since(ready, WAIT_TIMEOUT);
    untrusted_pty.send(b"/quit");
    untrusted_pty.wait_for_since(ready_frame, "/quit", WAIT_TIMEOUT);
    untrusted_pty.send(b"\r");
    let status = untrusted_pty.wait_exit(WAIT_TIMEOUT);
    let stripped = strip_ansi(&untrusted_pty.raw_output());
    assert!(
        status.success(),
        "untrusted session exited with {status:?}\n{stripped}"
    );
    assert!(
        !trusted_toml.exists(),
        "Continue untrusted must not create trusted.toml at {trusted_toml_display}"
    );

    // 3. Trust ('y') persists trusted.toml and opens the chat composer.
    let mut trust_pty = PtySession::spawn(
        build_chat_command(tmp.path(), &workdir, &config_path, &["--no-daemon"]),
        PTY_COLS,
        PTY_ROWS,
    );
    trust_pty.wait_for("Workspace Trust", WAIT_TIMEOUT);
    trust_pty.send(b"y");
    let ready = trust_pty.wait_for("Ask anything...", WAIT_TIMEOUT);
    let ready_frame = trust_pty.wait_for_frame_since(ready, WAIT_TIMEOUT);
    trust_pty.send(b"/quit");
    trust_pty.wait_for_since(ready_frame, "/quit", WAIT_TIMEOUT);
    trust_pty.send(b"\r");
    let status = trust_pty.wait_exit(WAIT_TIMEOUT);
    let stripped = strip_ansi(&trust_pty.raw_output());
    assert!(
        status.success(),
        "trusted session exited with {status:?}\n{stripped}"
    );
    assert!(
        trusted_toml.is_file(),
        "Trust must persist trusted.toml at {trusted_toml_display}"
    );
    let persisted = fs::read_to_string(&trusted_toml).expect("read trusted.toml");
    let canonical_workdir = fs::canonicalize(&workdir).expect("canonicalize workdir");
    assert!(
        persisted.contains(&canonical_workdir.display().to_string()),
        "trusted.toml should contain canonical workdir:\n{persisted}"
    );

    // 4. Relaunch skips the trust modal once the workspace is persisted.
    let mut relaunch_pty = PtySession::spawn(
        build_chat_command(tmp.path(), &workdir, &config_path, &["--no-daemon"]),
        PTY_COLS,
        PTY_ROWS,
    );
    let ready = relaunch_pty.wait_for("Ask anything...", WAIT_TIMEOUT);
    let ready_frame = relaunch_pty.wait_for_frame_since(ready, WAIT_TIMEOUT);
    relaunch_pty.send(b"/quit");
    relaunch_pty.wait_for_since(ready_frame, "/quit", WAIT_TIMEOUT);
    relaunch_pty.send(b"\r");
    let status = relaunch_pty.wait_exit(WAIT_TIMEOUT);
    let stripped = strip_ansi(&relaunch_pty.raw_output());
    assert!(
        status.success(),
        "relaunch session exited with {status:?}\n{stripped}"
    );
    assert!(
        !stripped.contains("Workspace Trust"),
        "relaunch in trusted workspace must skip trust modal:\n{stripped}"
    );
}

#[tokio::test]
async fn chat_tui_daemon_trust_modal_enforces_untrusted_against_trust_daemon() {
    const MARKER: &str = "PTY_DAEMON_TRUST_BOUNDARY_MARKER_99";

    let tmp = TempDir::new().expect("create temp dir");
    let workdir = create_dir(tmp.path(), "workdir");
    fs::write(
        workdir.join("AGENTS.md"),
        formatdoc! {"
            # instructions
            {MARKER}
        "},
    )
    .expect("write AGENTS.md");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("daemon-reply-ok")))
        .mount(&server)
        .await;

    let config_path = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");
    let socket_path = tmp.path().join("pty-trust.sock");
    let trusted_toml = tmp.path().join("xdg_state").join("ox").join("trusted.toml");
    let _guard = DaemonCleanupGuard {
        workdir: tmp.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    let mut start_cmd = isolated_ox_cmd(tmp.path());
    start_cmd.args([
        "daemon",
        "start",
        "--trust",
        "--no-session",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
    ]);
    let start_out = run_blocking_output(start_cmd, "ox daemon start --trust").await;
    assert!(start_out.status.success());

    // 1. Quit exits cleanly without persisting trust or creating a daemon session.
    let quit_cmd = build_daemon_chat_command(tmp.path(), &workdir, &socket_path, &config_path);
    let (quit_status, quit_stripped) = tokio::task::spawn_blocking(move || {
        let mut pty = PtySession::spawn(quit_cmd, PTY_COLS, PTY_ROWS);
        pty.wait_for("Workspace Trust", WAIT_TIMEOUT);
        pty.wait_for("AGENTS.md", WAIT_TIMEOUT);
        pty.send(b"q");
        let status = pty.wait_exit(WAIT_TIMEOUT);
        (status, strip_ansi(&pty.raw_output()))
    })
    .await
    .expect("quit pty task");
    assert!(
        quit_status.success(),
        "quit exited with {quit_status:?}\n{quit_stripped}"
    );
    assert!(!trusted_toml.exists());
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );

    // 2. Continue untrusted (Enter) enforces untrusted session even against `--trust` daemon.
    let untrusted_cmd = build_daemon_chat_command(tmp.path(), &workdir, &socket_path, &config_path);
    run_daemon_trust_choice_turn(untrusted_cmd, b"\r", b"check untrusted\r").await;
    assert!(!trusted_toml.exists());
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 1);
    assert!(!String::from_utf8_lossy(&requests[0].body).contains(MARKER));

    // 3. Trust ('y') persists trusted.toml and loads AGENTS.md marker on the daemon session.
    let trust_cmd = build_daemon_chat_command(tmp.path(), &workdir, &socket_path, &config_path);
    run_daemon_trust_choice_turn(trust_cmd, b"y", b"check trusted\r").await;
    assert!(trusted_toml.is_file());
    let persisted = fs::read_to_string(&trusted_toml).expect("read trusted.toml");
    let canonical_workdir = fs::canonicalize(&workdir).expect("canonicalize workdir");
    assert!(persisted.contains(&canonical_workdir.display().to_string()));
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains(MARKER));
}

fn create_dir(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::create_dir_all(&path).expect("create isolated test directory");
    path
}

fn build_daemon_chat_command(
    sandbox_root: &Path,
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(ox_bin());
    cmd.args([
        "chat",
        "--daemon",
        "--socket",
        &socket_path.display().to_string(),
    ]);
    cmd.arg("-C");
    cmd.arg(workdir);
    for (key, path) in prepare_xdg_sandbox(sandbox_root) {
        cmd.env(key, path);
    }
    cmd.env("OX_CONFIG", config_path);
    if let Some(path) = isolated_path() {
        cmd.env("PATH", path);
    }
    for key in isolated_env_removals() {
        cmd.env_remove(key);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd
}

async fn run_daemon_trust_choice_turn(
    cmd: CommandBuilder,
    choice_key: &'static [u8],
    prompt: &'static [u8],
) {
    let (status, stripped) = tokio::task::spawn_blocking(move || {
        let mut pty = PtySession::spawn(cmd, PTY_COLS, PTY_ROWS);
        pty.wait_for("Workspace Trust", WAIT_TIMEOUT);
        pty.send(choice_key);
        let ready = pty.wait_for("Ask anything...", WAIT_TIMEOUT);
        let ready_frame = pty.wait_for_frame_since(ready, WAIT_TIMEOUT);
        pty.send(prompt);
        let replied = pty.wait_for_since(ready_frame, "daemon-reply-ok", WAIT_TIMEOUT);
        // Wait for the idle placeholder suffix after `TurnEnd`. Matching
        // `"Ask anything..."` fails because cell diffing skips the shared `'n'`
        // at column 5 of `"Working..."` when redrawing the composer.
        let idle = pty.wait_for_since(replied, "(/help)", WAIT_TIMEOUT);
        let idle_frame = pty.wait_for_frame_since(idle, WAIT_TIMEOUT);
        pty.send(b"/quit");
        pty.wait_for_since(idle_frame, "/quit", WAIT_TIMEOUT);
        pty.send(b"\r");
        let status = pty.wait_exit(WAIT_TIMEOUT);
        (status, strip_ansi(&pty.raw_output()))
    })
    .await
    .expect("daemon trust pty task");
    assert!(
        status.success(),
        "session exited with {status:?}\n{stripped}"
    );
}

fn build_chat_command(
    sandbox_root: &Path,
    workdir: &Path,
    config_path: &Path,
    extra_args: &[&str],
) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(ox_bin());
    cmd.args(["chat", "--no-session"]);
    cmd.args(extra_args);
    cmd.arg("--config");
    cmd.arg(config_path);
    cmd.arg("-C");
    cmd.arg(workdir);
    for (key, path) in prepare_xdg_sandbox(sandbox_root) {
        cmd.env(key, path);
    }
    if let Some(path) = isolated_path() {
        cmd.env("PATH", path);
    }
    for key in isolated_env_removals() {
        cmd.env_remove(key);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd
}

#[derive(Default)]
struct PtyBuffer {
    bytes: Vec<u8>,
    closed: bool,
}

struct PtySession {
    child: Box<dyn Child + Send + Sync>,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    output: Arc<(Mutex<PtyBuffer>, Condvar)>,
    reader: Option<JoinHandle<()>>,
    exited: bool,
}

impl PtySession {
    fn spawn(cmd: CommandBuilder, cols: u16, rows: u16) -> Self {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open PTY pair");

        let child = pair
            .slave
            .spawn_command(cmd)
            .expect("spawn child attached to PTY");
        drop(pair.slave);

        let mut reader_handle = pair
            .master
            .try_clone_reader()
            .expect("clone PTY master reader");
        let writer = pair.master.take_writer().expect("take PTY master writer");
        let output = Arc::new((Mutex::new(PtyBuffer::default()), Condvar::new()));
        let reader_output = Arc::clone(&output);

        let reader = thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            loop {
                match reader_handle.read(&mut chunk) {
                    Ok(0) | Err(_) => {
                        let (lock, cvar) = &*reader_output;
                        let mut buf = lock.lock().expect("lock PTY output buffer");
                        buf.closed = true;
                        cvar.notify_all();
                        break;
                    }
                    Ok(n) => {
                        let (lock, cvar) = &*reader_output;
                        let mut buf = lock.lock().expect("lock PTY output buffer");
                        buf.bytes.extend_from_slice(&chunk[..n]);
                        cvar.notify_all();
                    }
                }
            }
        });

        Self {
            child,
            master: Some(pair.master),
            writer: Some(writer),
            output,
            reader: Some(reader),
            exited: false,
        }
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> usize {
        self.wait_for_since(0, needle, timeout)
    }

    fn wait_for_since(&self, mark: usize, needle: &str, timeout: Duration) -> usize {
        self.wait_until(mark, &format!("{needle:?}"), timeout, |tail| {
            strip_ansi(tail).contains(needle).then(|| {
                rfind_bytes(tail, needle.as_bytes()).map_or(tail.len(), |pos| pos + needle.len())
            })
        })
    }

    fn wait_for_frame_since(&self, mark: usize, timeout: Duration) -> usize {
        self.wait_until(mark, "synchronized frame", timeout, |tail| {
            find_bytes(tail, END_SYNC_UPDATE).map(|pos| pos + END_SYNC_UPDATE.len())
        })
    }

    fn wait_for_bytes_since(&self, mark: usize, needle: &[u8], timeout: Duration) -> usize {
        let expected = format!("\"{}\"", needle.escape_ascii());
        self.wait_until(mark, &expected, timeout, |tail| {
            find_bytes(tail, needle).map(|pos| pos + needle.len())
        })
    }

    fn wait_until(
        &self,
        mark: usize,
        expected: &str,
        timeout: Duration,
        mut find_end: impl FnMut(&[u8]) -> Option<usize>,
    ) -> usize {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.output;
        let mut buf = lock.lock().expect("lock PTY output buffer");

        loop {
            if let Some(tail) = buf.bytes.get(mark..)
                && let Some(end) = find_end(tail)
            {
                return mark + end;
            }
            if buf.closed {
                let stripped = strip_ansi(&buf.bytes);
                drop(buf);
                panic!(
                    "PTY closed before seeing {expected} past byte {mark}\n--- stripped output ---\n{stripped}"
                );
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let stripped = strip_ansi(&buf.bytes);
                drop(buf);
                panic!(
                    "timed out after {timeout:?} waiting for {expected} past byte {mark}\n--- stripped output ---\n{stripped}"
                );
            };
            let (guard, _) = cvar
                .wait_timeout(buf, remaining)
                .expect("wait on PTY output condvar");
            buf = guard;
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let writer = self.writer.as_mut().expect("PTY writer still open");
        writer.write_all(bytes).expect("write to PTY master");
        writer.flush().expect("flush PTY master");
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;

        loop {
            if let Some(status) = self.child.try_wait().expect("poll child exit status") {
                self.finish_after_exit();
                return status;
            }

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let stripped = strip_ansi(&self.raw_output());
                panic!(
                    "timed out after {timeout:?} waiting for child to exit\n--- stripped output ---\n{stripped}"
                );
            };

            let (lock, cvar) = &*self.output;
            let buf = lock.lock().expect("lock PTY output buffer");
            if buf.closed {
                drop(buf);
                let status = self.child.wait().expect("wait for closed child");
                self.finish_after_exit();
                return status;
            }
            _ = cvar
                .wait_timeout(buf, remaining.min(Duration::from_millis(50)))
                .expect("wait on PTY close condvar");
        }
    }

    fn raw_output(&self) -> Vec<u8> {
        let (lock, _) = &*self.output;
        lock.lock().expect("lock PTY output buffer").bytes.clone()
    }

    fn finish_after_exit(&mut self) {
        self.exited = true;
        self.writer.take();
        self.master.take();
        if let Some(handle) = self.reader.take() {
            _ = handle.join();
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.writer.take();
        self.master.take();
        if !self.exited {
            let pid = self.child.process_id();
            graceful_terminate_blocking(
                &mut *self.child,
                pid,
                true,
                TEST_SHUTDOWN_GRACE,
                |c| matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
                |c| {
                    _ = c.kill();
                    _ = c.wait();
                },
            );
            self.exited = true;
        }
        if let Some(handle) = self.reader.take() {
            _ = handle.join();
        }
    }
}

fn strip_ansi(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x20..=0x2f => {
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes(haystack, needle).is_some()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}
