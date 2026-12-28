//! Shared helpers for `ox` CLI integration tests.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

use indoc::formatdoc;
use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};
#[expect(unused_imports, reason = "re-exported for sibling integration tests")]
pub use ox_sys::process::{GracefulStdioChild, TEST_SHUTDOWN_GRACE, graceful_terminate_blocking};
use serde_json::{Value, json};
use wiremock::ResponseTemplate;

/// Path to the compiled `ox` binary under test.
pub fn ox_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ox")
}

/// Environment overrides cleared when isolating an `ox` child process.
pub const ISOLATED_ENV_REMOVALS: &[&str] = &[
    "OX_CONFIG",
    "OX_DAEMON_SOCKET",
    "OX_LOG",
    "OX_LOG_STDERR",
    "OX_MCP_SOCK",
    "OX_NO_DAEMON",
    "OX_SCHEDULE_STORE",
    "OX_STATS_DB",
    "OX_STATS_REPORT_DIR",
    "OX_STATUSLINE_SOCK",
    "RUST_LOG",
    "XDG_DATA_DIRS",
];

/// Returns all environment variables cleared when isolating an `ox` child process, including
/// standard CI detection variables from [`ox_sys::env::CI_ENV_VARS`].
pub fn isolated_env_removals() -> impl Iterator<Item = &'static str> {
    ISOLATED_ENV_REMOVALS
        .iter()
        .chain(ox_sys::env::CI_ENV_VARS.iter())
        .copied()
}

/// Builds an `ox` command isolated to `HOME` and XDG subdirectories under `root`.
pub fn isolated_ox_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(ox_bin());
    isolate_xdg_env(&mut cmd, root);
    cmd
}

/// Executes a blocking [`Command`] on Tokio's blocking thread pool and returns its [`Output`].
pub async fn run_blocking_output(mut cmd: Command, context: &'static str) -> Output {
    tokio::task::spawn_blocking(move || cmd.output().expect(context))
        .await
        .expect("join blocking command")
}

/// Isolates `HOME`, XDG directories, `PATH` (stripping host-installed `ox-plugin-*` binaries),
/// and plugin overrides for an `ox` child process under `root`.
pub fn isolate_xdg_env(cmd: &mut Command, root: &Path) {
    for (key, path) in prepare_xdg_sandbox(root) {
        cmd.env(key, path);
    }
    if let Some(path) = isolated_path() {
        cmd.env("PATH", path);
    }
    for key in isolated_env_removals() {
        cmd.env_remove(key);
    }
}

/// Returns `PATH` with non-system directories containing a host-installed `ox-plugin-*` binary
/// removed, so offline CLI tests only discover plugins built alongside `CARGO_BIN_EXE_ox` or
/// configured explicitly while preserving standard system directories (`/bin`, `/usr/bin`).
#[must_use]
pub fn isolated_path() -> Option<OsString> {
    let raw = std::env::var_os("PATH")?;
    let filtered = std::env::split_paths(&raw)
        .filter(|dir| is_standard_system_bin(dir) || !dir_has_ox_plugin(dir));
    std::env::join_paths(filtered).ok()
}

fn is_standard_system_bin(dir: &Path) -> bool {
    matches!(dir.to_str(), Some("/bin" | "/usr/bin"))
}

fn dir_has_ox_plugin(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("ox-plugin-"))
        })
    })
}

/// Creates isolated `HOME` and XDG subdirectories under `root` and returns their env pairs.
pub fn prepare_xdg_sandbox(root: &Path) -> [(&'static str, PathBuf); 6] {
    let home = root.join("home");
    let xdg_config = root.join("xdg_config");
    let xdg_data = root.join("xdg_data");
    let xdg_state = root.join("xdg_state");
    let xdg_cache = root.join("xdg_cache");
    let xdg_runtime = root.join("xdg_runtime");

    for dir in [
        &home,
        &xdg_config,
        &xdg_data,
        &xdg_state,
        &xdg_cache,
        &xdg_runtime,
    ] {
        std::fs::create_dir_all(dir).expect("create sandbox dir");
    }

    std::fs::set_permissions(&xdg_runtime, std::fs::Permissions::from_mode(0o700))
        .expect("set xdg_runtime permissions");

    [
        ("HOME", home),
        ("XDG_CONFIG_HOME", xdg_config),
        ("XDG_DATA_HOME", xdg_data),
        ("XDG_STATE_HOME", xdg_state),
        ("XDG_CACHE_HOME", xdg_cache),
        ("XDG_RUNTIME_DIR", xdg_runtime),
    ]
}

/// Writes an isolated TOML config pointing a `wire` provider at `base_url`.
pub fn write_mock_config(dir: &Path, wire: &str, base_url: &str, extra_toml: &str) -> PathBuf {
    let config_path = dir.join("ox.toml");
    let contents = formatdoc! {r#"
        default_model = "test"

        [providers.{TEST_PROVIDER}]
        wire = "{wire}"
        base_url = "{base_url}"
        api_key = "test-key"
        no_proxy = true

        [models.test]
        provider = "{TEST_PROVIDER}"
        model = "{TEST_MODEL}"
        {extra_toml}
    "#};
    std::fs::write(&config_path, contents).expect("write mock ox config");
    config_path
}

/// Builds a canned Anthropic SSE response streaming a single text block.
pub fn anthropic_text_sse(text: &str) -> String {
    sse_events(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "usage": { "input_tokens": 10 } },
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" },
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": text },
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": { "output_tokens": 5 },
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

/// Builds a canned Anthropic SSE response streaming a single tool call with default token counts.
pub fn anthropic_tool_call_sse(call_id: &str, name: &str, input: &Value) -> String {
    anthropic_tool_call_sse_with_tokens(call_id, name, input, 10)
}

/// Builds a canned Anthropic SSE response streaming a single tool call with `input_tokens`.
pub fn anthropic_tool_call_sse_with_tokens(
    call_id: &str,
    name: &str,
    input: &Value,
    input_tokens: u64,
) -> String {
    sse_events(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "usage": { "input_tokens": input_tokens } },
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": {},
                },
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": input.to_string(),
                },
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use" },
                "usage": { "output_tokens": 10 },
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

/// Formats a sequence of `(event, data)` pairs as an SSE body.
pub fn sse_events(events: &[(&str, Value)]) -> String {
    let mut body = String::new();
    for (event, data) in events {
        _ = writeln!(body, "event: {event}");
        _ = writeln!(body, "data: {data}");
        body.push('\n');
    }
    body
}

/// Builds a 200 OK SSE `ResponseTemplate` with `body`.
pub fn sse_response(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// Ensures workspace plugin binary `name` is built beside `ox` so auto-enablement works even when
/// running `cargo test -p ox` standalone.
pub fn build_sibling_plugin(name: &str) {
    let plugin_bin = Path::new(ox_bin()).with_file_name(name);
    if plugin_bin.exists() {
        return;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "-p", name, "--bin", name]);
    if let Some(profile_dir) = plugin_bin.parent() {
        if let Some(target_dir) = profile_dir.parent() {
            cmd.arg("--target-dir").arg(target_dir);
        }
        if let Some(profile) = profile_dir.file_name().and_then(std::ffi::OsStr::to_str) {
            match profile {
                "debug" => {}
                "release" => {
                    cmd.arg("--release");
                }
                other => {
                    cmd.args(["--profile", other]);
                }
            }
        }
    }
    let status = cmd.status().expect("build sibling plugin");
    assert!(status.success(), "building {name} failed");
    assert!(
        plugin_bin.exists(),
        "expected {name} binary at {}",
        plugin_bin.display()
    );
}

/// Ensures `ox-plugin-tools` is built beside `ox` once per test binary.
pub fn ensure_tools_plugin_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| build_sibling_plugin("ox-plugin-tools"));
}

/// Drop guard stopping an isolated test daemon on its socket path.
pub struct DaemonCleanupGuard {
    pub workdir: PathBuf,
    pub socket_path: PathBuf,
}

impl DaemonCleanupGuard {
    fn run_stop(&self, force: bool) -> std::io::Result<Output> {
        let mut stop_cmd = isolated_ox_cmd(&self.workdir);
        stop_cmd.args(["daemon", "stop"]);
        if force {
            stop_cmd.arg("--force");
        }
        stop_cmd.args(["--socket", &self.socket_path.display().to_string()]);
        stop_cmd.output()
    }
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        if matches!(self.run_stop(false), Ok(out) if out.status.success()) {
            return;
        }
        match self.run_stop(true) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!(
                    "DaemonCleanupGuard: `ox daemon stop --force` failed for {} (status={}): {}",
                    self.socket_path.display(),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(err) => {
                eprintln!(
                    "DaemonCleanupGuard: failed to spawn `ox daemon stop --force` for {}: {err}",
                    self.socket_path.display()
                );
            }
        }
    }
}
