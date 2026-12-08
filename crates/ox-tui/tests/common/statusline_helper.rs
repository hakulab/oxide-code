//! Synchronous private stdio `ox-plugin-statusline` helper for deterministic TUI preview scenes.

use std::env;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;

use ox_jsonrpc::{Request, Response};
use ox_tui::{App, StatusLineInput, StatusLineOutput, parse_ansi_line_slice};
use ratatui::text::Line;

const PLUGIN_BINARY_BASE: &str = "ox-plugin-statusline";

/// Long-lived private stdio `ox-plugin-statusline` child shared across preview scenes.
pub struct StatuslineHelper {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StatuslineHelper {
    /// Spawns a private stdio `ox-plugin-statusline` child process.
    ///
    /// # Panics
    ///
    /// Panics if `ox-plugin-statusline` cannot be found or spawned. Build it first with
    /// `cargo build -p ox-plugin-statusline`.
    pub fn spawn() -> Self {
        let bin = locate_statusline_binary().unwrap_or_else(|| {
            panic!(
                "could not locate `{PLUGIN_BINARY_BASE}` binary. Run \
                 `cargo build -p ox-plugin-statusline` first or set OX_PLUGIN_STATUSLINE_BIN"
            )
        });
        let mut child = Command::new(&bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", bin.display()));
        let stdin = child.stdin.take().expect("piped stdin must be available");
        let stdout = child.stdout.take().expect("piped stdout must be available");
        Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next_id: 1,
        }
    }

    /// Renders the statusline for `app` at `width` and stores the resulting lines on `app`.
    pub fn populate(&mut self, app: &mut App, width: u16) {
        let input = app.statusline_input(width);
        let lines = self.render_lines(&input);
        app.set_statusline_lines(lines);
    }

    /// Sends one `render` JSON-RPC request and parses the returned ANSI lines.
    pub fn render_lines(&mut self, input: &StatusLineInput) -> Vec<Line<'static>> {
        let id = self.next_id;
        self.next_id += 1;
        let params = serde_json::to_value(input).expect("StatusLineInput must serialize");
        let request = Request::new(id, "render", params);
        let mut payload = serde_json::to_vec(&request).expect("JSON-RPC request must serialize");
        payload.push(b'\n');

        let stdin = self.stdin.as_mut().expect("helper stdin must stay open");
        stdin
            .write_all(&payload)
            .and_then(|()| stdin.flush())
            .expect("writing to ox-plugin-statusline stdin must succeed");

        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .expect("reading from ox-plugin-statusline stdout must succeed");
        assert!(n > 0, "ox-plugin-statusline closed stdout unexpectedly");

        let response: Response =
            serde_json::from_str(line.trim()).expect("valid JSON-RPC response");
        let result = response
            .into_result()
            .expect("ox-plugin-statusline render returned an RPC error");
        let output: StatusLineOutput =
            serde_json::from_value(result).expect("valid StatusLineOutput payload");
        parse_ansi_line_slice(&output.lines)
    }
}

impl Drop for StatuslineHelper {
    fn drop(&mut self) {
        self.stdin.take();
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

fn locate_statusline_binary() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("OX_PLUGIN_STATUSLINE_BIN")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    let bin_name = format!("{PLUGIN_BINARY_BASE}{}", env::consts::EXE_SUFFIX);

    if let Ok(exe) = env::current_exe() {
        for dir in exe.ancestors().skip(1).take(6) {
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(&bin_name);
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    ensure_workspace_statusline_binary(&bin_name)
}

fn ensure_workspace_statusline_binary(bin_name: &str) -> Option<PathBuf> {
    static BUILT_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUILT_BIN
        .get_or_init(|| {
            let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)?;

            let default_bin = workspace_root.join("target/debug").join(bin_name);
            if default_bin.is_file() {
                return Some(default_bin);
            }

            let target_dir = workspace_root.join("target/statusline-test-bin");
            let built_bin = target_dir.join("debug").join(bin_name);
            if built_bin.is_file() {
                return Some(built_bin);
            }

            let status = Command::new(env!("CARGO"))
                .args([
                    "build",
                    "--quiet",
                    "--locked",
                    "-p",
                    PLUGIN_BINARY_BASE,
                    "--target-dir",
                ])
                .arg(&target_dir)
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .current_dir(workspace_root)
                .status()
                .ok()?;

            (status.success() && built_bin.is_file()).then_some(built_bin)
        })
        .clone()
}

fn is_file(path: &Path) -> bool {
    path.is_file()
}
