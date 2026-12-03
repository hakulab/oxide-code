//! Offline end-to-end integration tests for `ox acp` over child process stdio.

mod common;

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::common::{anthropic_text_sse, ox_bin, write_anthropic_config};

async fn send_json(stdin: &mut tokio::process::ChildStdin, msg: &Value) {
    let mut line = serde_json::to_string(msg).expect("serialize rpc message");
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write stdin");
    stdin.flush().await.expect("flush stdin");
}

async fn read_json(lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("timed out reading ACP stdout")
        .expect("read stdout")
        .expect("unexpected EOF from ACP server");
    serde_json::from_str(&line).expect("parse ACP JSON line")
}

fn spawn_acp_child(config: &std::path::Path, cwd: &std::path::Path) -> tokio::process::Child {
    Command::new(ox_bin())
        .arg("acp")
        .arg("--config")
        .arg(config)
        .arg("-C")
        .arg(cwd)
        .arg("--no-session")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ox acp")
}

#[tokio::test]
async fn acp_initialize_new_prompt_shutdown() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(anthropic_text_sse("hello from acp")),
        )
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, tmp.path());

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    // 1. initialize
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    let init_resp = read_json(&mut lines).await;
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    // 2. session/new
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": tmp.path() }
        }),
    )
    .await;
    let new_resp = read_json(&mut lines).await;
    assert_eq!(new_resp["id"], 2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 3. session/prompt
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "say hello" }]
            }
        }),
    )
    .await;

    let mut saw_update = false;
    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            saw_update = true;
            continue;
        }
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };
    assert!(
        saw_update,
        "expected at least one session/update notification"
    );
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    // 4. shutdown
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "shutdown",
            "params": {}
        }),
    )
    .await;
    let shutdown_resp = read_json(&mut lines).await;
    assert_eq!(shutdown_resp["id"], 4);

    let status = child.wait().await.expect("wait ox acp");
    assert!(status.success(), "ox acp exited with {status}");
}

#[tokio::test]
async fn acp_cancel_in_flight_prompt() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");

    let request_started = Arc::new(Notify::new());
    let request_started_clone = Arc::clone(&request_started);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            request_started_clone.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .insert_header("content-type", "text/event-stream")
                .set_body_string(anthropic_text_sse("too late"))
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, tmp.path());

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    _ = read_json(&mut lines).await;

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": tmp.path() }
        }),
    )
    .await;
    let new_resp = read_json(&mut lines).await;
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // Start slow prompt, then cancel it while in flight.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "slow prompt" }]
            }
        }),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(5), request_started.notified())
        .await
        .expect("timed out waiting for in-flight request");

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id }
        }),
    )
    .await;

    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "shutdown",
            "params": {}
        }),
    )
    .await;
    let shutdown_resp = read_json(&mut lines).await;
    assert_eq!(shutdown_resp["id"], 4);

    let status = child.wait().await.expect("wait ox acp");
    assert!(status.success(), "ox acp exited with {status}");
}
