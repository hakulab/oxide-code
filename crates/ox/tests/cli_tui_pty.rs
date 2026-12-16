//! Offline real-PTY smoke test for the interactive `ox chat` TUI.

use std::fs;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use indoc::formatdoc;
use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use tempfile::TempDir;

const OX_BIN: &str = env!("CARGO_BIN_EXE_ox");
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PTY_COLS: u16 = 120;
const PTY_ROWS: u16 = 100;
const END_SYNC_UPDATE: &[u8] = b"\x1b[?2026l";
const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

#[test]
fn chat_tui_real_pty_smoke() {
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = create_dir(tmp.path(), "workdir");
    let home = create_dir(tmp.path(), "home");
    let xdg_config = create_dir(tmp.path(), "xdg-config");
    let xdg_data = create_dir(tmp.path(), "xdg-data");
    let xdg_state = create_dir(tmp.path(), "xdg-state");
    let xdg_cache = create_dir(tmp.path(), "xdg-cache");
    let config_path = write_offline_config(tmp.path());

    let mut cmd = CommandBuilder::new(OX_BIN);
    cmd.args(["chat", "--trust", "--no-session"]);
    cmd.arg("--config");
    cmd.arg(&config_path);
    cmd.arg("-C");
    cmd.arg(&workdir);
    cmd.env("HOME", &home);
    cmd.env("XDG_CONFIG_HOME", &xdg_config);
    cmd.env("XDG_DATA_HOME", &xdg_data);
    cmd.env("XDG_STATE_HOME", &xdg_state);
    cmd.env("XDG_CACHE_HOME", &xdg_cache);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");

    let mut pty = PtySession::spawn(cmd, PTY_COLS, PTY_ROWS);

    pty.wait_for("Ask anything...", WAIT_TIMEOUT);
    let after_ready = pty.wait_for("/help", WAIT_TIMEOUT);
    pty.wait_for_frame_since(after_ready, WAIT_TIMEOUT);

    pty.send(b"/help\r");
    pty.wait_for("Slash Commands", WAIT_TIMEOUT);

    pty.send(b"/context\r");
    pty.wait_for("Context Breakdown", WAIT_TIMEOUT);
    pty.wait_for("Free space", WAIT_TIMEOUT);
    let after_total = pty.wait_for("Total", WAIT_TIMEOUT);
    let after_context = pty.wait_for_frame_since(after_total, WAIT_TIMEOUT);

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

fn create_dir(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::create_dir_all(&path).expect("create isolated test directory");
    path
}

fn write_offline_config(dir: &Path) -> PathBuf {
    let config_path = dir.join("config.toml");
    let contents = formatdoc! {r#"
        default_model = "test"

        [providers.{TEST_PROVIDER}]
        wire = "anthropic"
        base_url = "http://127.0.0.1:1"
        api_key = "test-key"
        no_proxy = true

        [models.test]
        provider = "{TEST_PROVIDER}"
        model = "{TEST_MODEL}"
    "#};
    fs::write(&config_path, contents).expect("write offline test config");
    config_path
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
            _ = self.child.kill();
            _ = self.child.wait();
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
