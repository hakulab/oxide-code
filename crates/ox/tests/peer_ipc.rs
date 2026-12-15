//! Offline two-process integration test for cross-process `ox` peer discovery and messaging.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request};

use crate::common::{anthropic_text_sse, ox_bin, sse_events, sse_response, write_mock_config};

const PEER_TEST_TIMEOUT: Duration = Duration::from_secs(15);

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.as_ref().expect("child still running").id()
    }

    fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0
            .take()
            .expect("child still running")
            .wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            _ = child.kill();
            _ = child.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_ox_processes_discover_and_exchange_peer_messages() {
    let dir = TempDir::new().expect("create temp dir");
    let runtime_dir = dir.path().join("run");
    std::fs::create_dir_all(&runtime_dir).expect("create runtime dir");

    let receiver_server = MockServer::start().await;
    let sender_server = MockServer::start().await;
    let receiver_cfg = write_named_config(dir.path(), "receiver.toml", &receiver_server.uri());
    let sender_cfg = write_named_config(dir.path(), "sender.toml", &sender_server.uri());

    let (receiver_ready_rx, release_receiver_tx, receiver_turns) =
        mount_receiver_mock(&receiver_server).await;

    let receiver_child = ChildGuard(Some(
        isolated_ox_cmd(dir.path(), &runtime_dir)
            .args(["run", "-p", "start receiver", "--config"])
            .arg(&receiver_cfg)
            .args(["-C"])
            .arg(dir.path())
            .arg("--no-session")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn receiver ox process"),
    ));
    let receiver_pid = receiver_child.id();

    tokio::task::spawn_blocking(move || {
        receiver_ready_rx
            .recv_timeout(PEER_TEST_TIMEOUT)
            .expect("receiver ox process should reach turn 1");
    })
    .await
    .expect("join ready wait");

    let live_before = run_sessions_live_json(dir.path(), &runtime_dir).await;
    assert_eq!(
        live_before.len(),
        1,
        "expected exactly one live receiver session: {live_before:?}"
    );
    assert_eq!(
        live_before[0]["pid"].as_u64(),
        Some(u64::from(receiver_pid))
    );
    let receiver_session_id = live_before[0]["session_id"]
        .as_str()
        .expect("receiver session_id")
        .to_owned();
    let receiver_peer_id = format!("session:{receiver_session_id}");

    let sender_turns = mount_sender_mock(&sender_server, receiver_peer_id).await;

    let sender_output = run_ox_process(
        dir.path(),
        &runtime_dir,
        &sender_cfg,
        "discover and message peer",
    )
    .await;

    let sender_stdout = String::from_utf8_lossy(&sender_output.stdout);
    let sender_stderr = String::from_utf8_lossy(&sender_output.stderr);
    assert!(
        sender_output.status.success(),
        "sender ox run failed: stdout={sender_stdout} stderr={sender_stderr}"
    );
    assert!(
        sender_stdout.contains("sender delivered mail"),
        "stdout={sender_stdout} stderr={sender_stderr}"
    );
    assert_eq!(sender_turns.load(Ordering::SeqCst), 3);

    release_receiver_tx
        .send(())
        .expect("release receiver turn 0");

    let receiver_output = tokio::task::spawn_blocking(move || {
        receiver_child
            .wait_with_output()
            .expect("wait for receiver ox process")
    })
    .await
    .expect("join receiver process");

    let receiver_stdout = String::from_utf8_lossy(&receiver_output.stdout);
    let receiver_stderr = String::from_utf8_lossy(&receiver_output.stderr);
    assert!(
        receiver_output.status.success(),
        "receiver ox run failed: stdout={receiver_stdout} stderr={receiver_stderr}"
    );
    assert!(
        receiver_stdout.contains("receiver initial reply"),
        "stdout={receiver_stdout} stderr={receiver_stderr}"
    );
    assert!(
        receiver_stdout.contains("receiver got peer mail"),
        "stdout={receiver_stdout} stderr={receiver_stderr}"
    );
    assert!(
        receiver_stderr.contains("[peer]") && receiver_stderr.contains("hello from sender process"),
        "expected [peer] steering output on receiver stderr: {receiver_stderr}"
    );
    assert_eq!(receiver_turns.load(Ordering::SeqCst), 2);

    let live_after = run_sessions_live_json(dir.path(), &runtime_dir).await;
    assert!(
        live_after.is_empty(),
        "expected peer registry to be empty after both processes exit: {live_after:?}"
    );
}

fn write_named_config(dir: &Path, filename: &str, base_url: &str) -> PathBuf {
    let default_path = write_mock_config(dir, "anthropic", base_url, "");
    let target = dir.join(filename);
    std::fs::rename(&default_path, &target).expect("rename mock config");
    target
}

async fn mount_receiver_mock(
    server: &MockServer,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>, Arc<AtomicUsize>) {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let ready_tx = Mutex::new(Some(ready_tx));
    let release_rx = Mutex::new(release_rx);
    let turns = Arc::new(AtomicUsize::new(0));
    let turns_clone = Arc::clone(&turns);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let turn = turns_clone.fetch_add(1, Ordering::SeqCst);
            if turn == 0 {
                if let Some(tx) = ready_tx.lock().expect("lock ready tx").take() {
                    _ = tx.send(());
                }
                release_rx
                    .lock()
                    .expect("lock release rx")
                    .recv_timeout(PEER_TEST_TIMEOUT)
                    .expect("release receiver turn 0 before timeout");
                sse_response(anthropic_text_sse("receiver initial reply"))
            } else {
                let req_json: Value =
                    serde_json::from_slice(&req.body).expect("parse receiver follow-up request");
                let req_text = req_json.to_string();
                assert!(
                    req_text.contains("hello from sender process"),
                    "expected peer message in receiver turn 2 request: {req_text}"
                );
                sse_response(anthropic_text_sse("receiver got peer mail"))
            }
        })
        .mount(server)
        .await;

    (ready_rx, release_tx, turns)
}

fn isolated_ox_cmd(home_dir: &Path, runtime_dir: &Path) -> Command {
    let mut cmd = Command::new(ox_bin());
    cmd.current_dir(home_dir)
        .env("HOME", home_dir)
        .env("XDG_CONFIG_HOME", home_dir.join("config"))
        .env("XDG_DATA_HOME", home_dir.join("data"))
        .env("XDG_STATE_HOME", home_dir.join("state"))
        .env("XDG_CACHE_HOME", home_dir.join("cache"))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("OX_LOG", "error");
    cmd
}

async fn run_sessions_live_json(home_dir: &Path, runtime_dir: &Path) -> Vec<Value> {
    let home = home_dir.to_path_buf();
    let runtime = runtime_dir.to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        isolated_ox_cmd(&home, &runtime)
            .args(["sessions", "live", "--json"])
            .output()
            .expect("run ox sessions live --json")
    })
    .await
    .expect("join sessions live");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "ox sessions live --json failed: stdout={stdout} stderr={stderr}"
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|err| panic!("invalid JSON from ox sessions live --json: {err}\n{stdout}"))
}

async fn mount_sender_mock(server: &MockServer, target_peer_id: String) -> Arc<AtomicUsize> {
    let turns = Arc::new(AtomicUsize::new(0));
    let turns_clone = Arc::clone(&turns);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let turn = turns_clone.fetch_add(1, Ordering::SeqCst);
            if turn == 0 {
                sse_response(anthropic_tool_call_sse(
                    "call_list",
                    "list_peers",
                    &json!({}),
                ))
            } else if turn == 1 {
                let req_json: Value =
                    serde_json::from_slice(&req.body).expect("parse sender turn 2 request");
                let req_text = req_json.to_string();
                assert!(
                    req_text.contains(&target_peer_id),
                    "expected list_peers output to contain {target_peer_id}: {req_text}"
                );
                sse_response(anthropic_tool_call_sse(
                    "call_send",
                    "send_message",
                    &json!({
                        "to": target_peer_id,
                        "body": "hello from sender process"
                    }),
                ))
            } else {
                let req_json: Value =
                    serde_json::from_slice(&req.body).expect("parse sender turn 3 request");
                let req_text = req_json.to_string();
                assert!(
                    req_text.contains("Sent message #"),
                    "expected send_message confirmation in turn 3 request: {req_text}"
                );
                sse_response(anthropic_text_sse("sender delivered mail"))
            }
        })
        .mount(server)
        .await;

    turns
}

fn anthropic_tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let input_json = serde_json::to_string(input).expect("serialize tool input");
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
                "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} },
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": input_json },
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
                "usage": { "output_tokens": 5 },
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

async fn run_ox_process(
    home_dir: &Path,
    runtime_dir: &Path,
    config_path: &Path,
    prompt: &str,
) -> Output {
    let home = home_dir.to_path_buf();
    let runtime = runtime_dir.to_path_buf();
    let config = config_path.to_path_buf();
    let prompt = prompt.to_owned();
    tokio::task::spawn_blocking(move || {
        isolated_ox_cmd(&home, &runtime)
            .args(["run", "-p", &prompt, "--config"])
            .arg(&config)
            .args(["-C"])
            .arg(&home)
            .arg("--no-session")
            .output()
            .expect("run ox process")
    })
    .await
    .expect("join ox process")
}
