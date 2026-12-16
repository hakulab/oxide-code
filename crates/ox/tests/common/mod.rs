//! Shared helpers for offline `ox` CLI integration tests.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use indoc::formatdoc;
use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};
use serde_json::{Value, json};
use wiremock::ResponseTemplate;

/// Path to the compiled `ox` binary under test.
pub fn ox_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ox")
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
