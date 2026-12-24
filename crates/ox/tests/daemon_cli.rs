//! Offline hermetic CLI integration tests for `ox daemon`, `ox attach`, `ox run --daemon`, and
//! `ox acp --daemon`.

#[expect(
    dead_code,
    reason = "shared test helpers used across integration test binaries"
)]
mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::Stdio;

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use crate::common::{
    anthropic_text_sse, isolated_ox_cmd, run_blocking_output, sse_response, write_mock_config,
};

#[tokio::test]
async fn daemon_start_status_run_acp_and_stop_roundtrip() {
    let dir = TempDir::new().expect("tempdir");
    let server = MockServer::start().await;
    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("ox-test.sock");
    let session_db = dir.path().join("sessions.db");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("hello from daemon")))
        .mount(&server)
        .await;

    // 1. Status before start reports stopped cleanly (both JSON and human text).
    let parsed = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(parsed["running"], json!(false));
    let text_stopped = fetch_daemon_status_text(dir.path(), &socket_path).await;
    assert!(
        text_stopped.contains("ox daemon: stopped"),
        "text={text_stopped}"
    );

    // 2. Start daemon in background with explicit config and socket.
    let mut start_cmd = isolated_ox_cmd(dir.path());
    start_cmd.args([
        "daemon",
        "start",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
        "--session-db",
        &session_db.display().to_string(),
    ]);
    let out = run_blocking_output(start_cmd, "ox daemon start").await;
    assert!(
        out.status.success(),
        "start failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("ox daemon started"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    // 3. `ox run --daemon`, `ox run --daemon --detach`, and `ox attach --observer`.
    exercise_run_and_attach(dir.path(), &socket_path, &config_path, &session_db).await;

    // 4. Status now reports running with >= 1 live session (both JSON and human text).
    let running_json = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(running_json["running"], json!(true));
    assert!(running_json["status"]["liveSessions"].as_u64().unwrap_or(0) >= 1);
    let text_running = fetch_daemon_status_text(dir.path(), &socket_path).await;
    assert!(
        text_running.contains("ox daemon: running"),
        "text={text_running}"
    );

    // 5. `ox acp --daemon` bridges stdio <-> Unix socket; ACP `shutdown` closes only the bridge.
    exercise_acp_daemon_bridge(dir.path(), &socket_path, &config_path).await;

    // 5b. `ox daemon restart` restarts the running daemon cleanly on the same socket.
    exercise_daemon_restart(dir.path(), &socket_path, &config_path, &session_db).await;

    // 6. Stop daemon cleanly and confirm status reports stopped.
    let mut stop_cmd = isolated_ox_cmd(dir.path());
    stop_cmd.args([
        "daemon",
        "stop",
        "--socket",
        &socket_path.display().to_string(),
    ]);
    let out = run_blocking_output(stop_cmd, "ox daemon stop").await;
    assert!(
        out.status.success(),
        "stop failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let after_json = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(after_json["running"], json!(false));
}

async fn fetch_daemon_status(workdir: &Path, socket_path: &Path) -> Value {
    let mut cmd = isolated_ox_cmd(workdir);
    cmd.args([
        "daemon",
        "status",
        "--json",
        "--socket",
        &socket_path.display().to_string(),
    ]);
    let out = run_blocking_output(cmd, "ox daemon status").await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json status")
}

async fn fetch_daemon_status_text(workdir: &Path, socket_path: &Path) -> String {
    let mut cmd = isolated_ox_cmd(workdir);
    cmd.args([
        "daemon",
        "status",
        "--socket",
        &socket_path.display().to_string(),
    ]);
    let out = run_blocking_output(cmd, "ox daemon status (text)").await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn exercise_daemon_restart(
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
    session_db: &Path,
) {
    let mut restart_cmd = isolated_ox_cmd(workdir);
    restart_cmd.args([
        "daemon",
        "restart",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
        "--session-db",
        &session_db.display().to_string(),
    ]);
    let out = run_blocking_output(restart_cmd, "ox daemon restart").await;
    assert!(
        out.status.success(),
        "restart failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after_restart = fetch_daemon_status(workdir, socket_path).await;
    assert_eq!(after_restart["running"], json!(true));
}

async fn exercise_run_and_attach(
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
    session_db: &Path,
) {
    let mut run_cmd = isolated_ox_cmd(workdir);
    run_cmd.args([
        "run",
        "--daemon",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
        "--session-db",
        &session_db.display().to_string(),
        "-C",
        &workdir.display().to_string(),
        "-p",
        "say hi",
    ]);
    let out = run_blocking_output(run_cmd, "ox run --daemon").await;
    assert!(
        out.status.success(),
        "ox run --daemon failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        run_stdout.contains("hello from daemon"),
        "unexpected stdout: {run_stdout}"
    );

    let mut detach_cmd = isolated_ox_cmd(workdir);
    detach_cmd.args([
        "run",
        "--daemon",
        "--detach",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
        "--session-db",
        &session_db.display().to_string(),
        "-C",
        &workdir.display().to_string(),
        "-p",
        "detached turn",
    ]);
    let out = run_blocking_output(detach_cmd, "ox run --daemon --detach").await;
    assert!(
        out.status.success(),
        "ox run --daemon --detach failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let detached_session_id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(
        !detached_session_id.is_empty(),
        "expected detached session ID"
    );

    let mut attach_cmd = isolated_ox_cmd(workdir);
    attach_cmd
        .args([
            "attach",
            &detached_session_id,
            "--observer",
            "--socket",
            &socket_path.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut child = attach_cmd.spawn().expect("spawn ox attach --observer");
        let stderr = child.stderr.take().expect("attach stderr");
        let mut reader = BufReader::new(stderr);
        let mut header = String::new();
        reader.read_line(&mut header).expect("read attach header");
        assert!(
            header.contains(&format!("[daemon] attached to {detached_session_id}")),
            "unexpected attach header: {header}"
        );
        let pid = child.id().to_string();
        let kill_status = std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .expect("send SIGINT to ox attach");
        assert!(kill_status.success());
        let status = child.wait().expect("wait ox attach");
        assert!(status.success(), "ox attach exited with {status}");
    })
    .await
    .expect("attach task ok");
}

async fn exercise_acp_daemon_bridge(workdir: &Path, socket_path: &Path, config_path: &Path) {
    let mut acp_cmd = isolated_ox_cmd(workdir);
    acp_cmd
        .args([
            "acp",
            "--daemon",
            "--socket",
            &socket_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    tokio::task::spawn_blocking(move || {
        let mut child = acp_cmd.spawn().expect("spawn ox acp --daemon");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);

        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } })
        )
        .expect("write init");
        stdin.flush().expect("flush init");
        let mut line = String::new();
        reader.read_line(&mut line).expect("read init resp");
        let init_resp: Value = serde_json::from_str(&line).expect("parse init resp");
        assert_eq!(init_resp["id"], json!(1));
        assert_eq!(init_resp["result"]["protocolVersion"], json!(1));

        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {} })
        )
        .expect("write shutdown");
        stdin.flush().expect("flush shutdown");
        line.clear();
        reader.read_line(&mut line).expect("read shutdown resp");
        let shut_resp: Value = serde_json::from_str(&line).expect("parse shutdown resp");
        assert_eq!(shut_resp["id"], json!(2));
        drop(stdin);

        let status = child.wait().expect("wait acp bridge");
        assert!(status.success(), "acp bridge exited with {status}");
    })
    .await
    .expect("acp bridge task ok");
}
