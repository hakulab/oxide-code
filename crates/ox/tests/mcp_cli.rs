//! End-to-end Unix socket integration test for `ox-plugin-mcp --listen` and `ox mcp`.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{build_sibling_plugin, isolated_ox_cmd, ox_bin};

const SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_POLL_INTERVAL: Duration = Duration::from_millis(25);

struct MockMcpResponder;

impl Respond for MockMcpResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("valid JSON-RPC");
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        match body["method"].as_str() {
            Some("initialize") => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                }
            })),

            Some("notifications/initialized") => ResponseTemplate::new(202),

            Some("tools/list") => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "echo",
                            "description": "Echo back the provided text",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "text": { "type": "string" } }
                            }
                        },
                        {
                            "name": "fail",
                            "description": "Always returns an error",
                            "inputSchema": { "type": "object" }
                        }
                    ]
                }
            })),

            Some("tools/call") => {
                let name = body["params"]["name"].as_str().unwrap_or_default();
                if name == "echo" {
                    let text = body["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap_or_default();
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "boom from mcp" }],
                            "isError": true
                        }
                    }))
                }
            }

            _ => ResponseTemplate::new(400),
        }
    }
}

#[tokio::test]
async fn ox_mcp_list_and_call_pipe_over_unix_socket() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rpc"))
        .respond_with(MockMcpResponder)
        .mount(&server)
        .await;

    build_sibling_plugin("ox-plugin-mcp");
    let ox_bin = Path::new(ox_bin());
    let plugin_bin = ox_bin.with_file_name("ox-plugin-mcp");

    let dir = tempfile::tempdir().expect("tempdir");
    let sandbox = tempfile::tempdir().expect("sandbox tempdir");
    let sock = dir.path().join("mcp.sock");

    let mut plugin = tokio::process::Command::new(&plugin_bin)
        .args([
            "--http",
            &format!("demo={}/rpc", server.uri()),
            "--listen",
            sock.to_str().expect("utf8 sock path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ox-plugin-mcp");

    wait_for_socket(&mut plugin, &sock).await;

    // `ox mcp list --socket <sock>`
    let mut list_cmd = isolated_ox_cmd(sandbox.path());
    list_cmd.args(["mcp", "list", "--socket", sock.to_str().expect("utf8")]);
    let list_out = tokio::task::spawn_blocking(move || list_cmd.output().expect("run ox mcp list"))
        .await
        .expect("join ox mcp list");
    assert!(
        list_out.status.success(),
        "ox mcp list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8(list_out.stdout).expect("utf8");
    assert!(list_stdout.contains("demo__echo\tEcho back the provided text"));

    // `OX_MCP_SOCK=<sock> ox mcp list --json`
    let mut list_json_cmd = isolated_ox_cmd(sandbox.path());
    list_json_cmd
        .args(["mcp", "list", "--json"])
        .env("OX_MCP_SOCK", &sock);
    let list_json_out = tokio::task::spawn_blocking(move || {
        list_json_cmd.output().expect("run ox mcp list --json")
    })
    .await
    .expect("join ox mcp list --json");
    assert!(list_json_out.status.success());
    let tools: Value = serde_json::from_slice(&list_json_out.stdout).expect("json array");
    assert_eq!(tools.as_array().map(Vec::len), Some(2));

    // `echo '{"text":"hello pipe"}' | OX_MCP_SOCK=<sock> ox mcp call demo__echo`
    let mut call_cmd = isolated_ox_cmd(sandbox.path());
    call_cmd
        .args(["mcp", "call", "demo__echo"])
        .env("OX_MCP_SOCK", &sock)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let call_out = tokio::task::spawn_blocking(move || {
        let mut call_child = call_cmd.spawn().expect("spawn ox mcp call");
        call_child
            .stdin
            .take()
            .expect("stdin")
            .write_all(br#"{"text":"hello pipe"}"#)
            .expect("write stdin");
        call_child.wait_with_output().expect("wait ox mcp call")
    })
    .await
    .expect("join ox mcp call");
    assert!(
        call_out.status.success(),
        "ox mcp call failed: {}",
        String::from_utf8_lossy(&call_out.stderr)
    );
    assert_eq!(
        String::from_utf8(call_out.stdout).expect("utf8"),
        "hello pipe\n"
    );

    // Non-zero exit code on `is_error: true`
    let mut fail_cmd = isolated_ox_cmd(sandbox.path());
    fail_cmd
        .args(["mcp", "call", "demo__fail", "{}"])
        .env("OX_MCP_SOCK", &sock);
    let fail_out =
        tokio::task::spawn_blocking(move || fail_cmd.output().expect("run ox mcp call fail"))
            .await
            .expect("join ox mcp call fail");
    assert!(!fail_out.status.success());
    assert!(String::from_utf8_lossy(&fail_out.stderr).contains("boom from mcp"));

    // Close plugin stdin and verify clean shutdown + socket cleanup.
    drop(plugin.stdin.take());
    let plugin_status = plugin.wait().await.expect("wait plugin");
    assert!(plugin_status.success());
    assert!(!sock.exists(), "socket file should be removed on shutdown");
}

async fn wait_for_socket(plugin: &mut tokio::process::Child, sock: &Path) {
    let start = Instant::now();
    let deadline = start + SOCKET_WAIT_TIMEOUT;
    loop {
        if sock.exists() {
            return;
        }
        if let Some(status) = plugin.try_wait().expect("poll ox-plugin-mcp") {
            let stderr = drain_stderr(plugin).await;
            panic!("ox-plugin-mcp exited before creating socket ({status}): {stderr}");
        }
        if Instant::now() >= deadline {
            _ = plugin.start_kill();
            _ = plugin.wait().await;
            let stderr = drain_stderr(plugin).await;
            let elapsed = start.elapsed();
            let sock_path = sock.display();
            panic!("ox-plugin-mcp did not create socket {sock_path} within {elapsed:?}: {stderr}");
        }
        tokio::time::sleep(SOCKET_POLL_INTERVAL).await;
    }
}

async fn drain_stderr(child: &mut tokio::process::Child) -> String {
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        _ = pipe.read_to_string(&mut stderr).await;
    }
    stderr
}
