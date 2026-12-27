//! Offline hermetic CLI integration tests for `ox daemon`, `ox attach`, `ox run --daemon`, and
//! `ox acp --daemon`.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use indoc::formatdoc;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use crate::common::{
    anthropic_text_sse, isolated_ox_cmd, run_blocking_output, sse_response, write_mock_config,
};

struct DaemonCleanupGuard {
    workdir: PathBuf,
    socket_path: PathBuf,
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        let mut stop_cmd = isolated_ox_cmd(&self.workdir);
        stop_cmd.args([
            "daemon",
            "stop",
            "--force",
            "--socket",
            &self.socket_path.display().to_string(),
        ]);
        _ = stop_cmd.output();
    }
}

#[test]
fn acp_bridge_and_run_reject_conflicting_daemon_client_overrides_before_connecting() {
    let dir = TempDir::new().expect("tempdir");
    _ = write_xdg_mock_config(
        dir.path(),
        "anthropic",
        "http://localhost",
        "[daemon]\nenabled = true",
    );

    for flags in [&["--daemon"][..], &[]] {
        let output = isolated_ox_cmd(dir.path())
            .args(["acp", "--mode", "plan"])
            .args(flags)
            .output()
            .expect("run ox acp");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("--mode") && stderr.contains("--no-daemon"),
            "{stderr}"
        );
    }

    // `--trust`, `--config`, `--session-db`, and `--no-session` are rejected in both
    // `ox run --daemon` and `ox acp --daemon` so per-invocation overrides cannot diverge from or
    // widen the shared daemon.
    for (subcommand, base_args) in [
        ("run", &["run", "--daemon", "-p", "hi"][..]),
        ("acp", &["acp", "--daemon"][..]),
    ] {
        for (flag, extra) in [
            ("--trust", &["--trust"][..]),
            ("--no-session", &["--no-session"][..]),
            ("--session-db", &["--session-db", "/tmp/other.db"][..]),
            ("--config", &["--config", "/tmp/other.toml"][..]),
        ] {
            let out = isolated_ox_cmd(dir.path())
                .args(base_args)
                .args(extra)
                .output()
                .expect("run daemon client command");
            assert!(
                !out.status.success(),
                "{subcommand} {flag} must be rejected"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(flag) && stderr.contains("--no-daemon"),
                "subcommand={subcommand} flag={flag} stderr={stderr}"
            );
        }
    }
}

#[tokio::test]
async fn daemon_start_status_run_acp_and_stop_roundtrip() {
    let dir = TempDir::new().expect("tempdir");
    let server = MockServer::start().await;
    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("ox-test.sock");
    let session_db = dir.path().join("sessions.db");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("hello from daemon")))
        .mount(&server)
        .await;

    let parsed = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(parsed["running"], json!(false));
    let text_stopped = fetch_daemon_status_text(dir.path(), &socket_path).await;
    assert!(
        text_stopped.contains("ox daemon: stopped"),
        "text={text_stopped}"
    );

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

    exercise_run_and_attach(dir.path(), &socket_path).await;

    let running_json = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(running_json["running"], json!(true));
    assert!(running_json["status"]["liveSessions"].as_u64().unwrap_or(0) >= 1);
    let pid_before_acp = running_json["status"]["pid"].as_u64().expect("daemon pid");
    let text_running = fetch_daemon_status_text(dir.path(), &socket_path).await;
    assert!(
        text_running.contains("ox daemon: running"),
        "text={text_running}"
    );

    exercise_acp_daemon_bridge(dir.path(), &socket_path).await;

    let after_acp = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(
        after_acp["status"]["pid"].as_u64(),
        Some(pid_before_acp),
        "ox acp --daemon shutdown must not terminate the daemon"
    );

    exercise_daemon_restart(
        dir.path(),
        &socket_path,
        &config_path,
        &session_db,
        pid_before_acp,
    )
    .await;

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

#[tokio::test]
async fn ox_run_daemon_transparently_autostarts_daemon() {
    let dir = TempDir::new().expect("tempdir");
    let server = MockServer::start().await;
    _ = write_xdg_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("autostart.sock");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("autostart ok")))
        .mount(&server)
        .await;

    // Pass relative `-C .` from `workdir` to verify `ox run --daemon` resolves it to an absolute
    // path before sending `cwd` to the daemon.
    let mut run_cmd = isolated_ox_cmd(dir.path());
    run_cmd.current_dir(&workdir).args([
        "run",
        "--daemon",
        "--socket",
        &socket_path.display().to_string(),
        "-C",
        ".",
        "-p",
        "trigger autostart",
    ]);
    let out = run_blocking_output(run_cmd, "ox run --daemon (autostart)").await;
    assert!(
        out.status.success(),
        "autostart run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("autostart ok"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    let status = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(status["running"], json!(true));
    assert_eq!(status["status"]["autoStarted"], json!(true));
    let canonical_workdir = std::fs::canonicalize(&workdir).expect("canonical workdir");
    assert_eq!(
        status["sessions"][0]["cwd"],
        json!(canonical_workdir.display().to_string()),
        "relative `-C .` must resolve to the caller's absolute workdir: {status}"
    );
}

#[tokio::test]
async fn ox_run_daemon_honors_ox_config_env_var_while_rejecting_cli_config_flag() {
    let dir = TempDir::new().expect("tempdir");
    let server = MockServer::start().await;
    let socket_path = dir.path().join("env-config.sock");
    let socket_display = socket_path.display();
    let env_config = write_mock_config(
        dir.path(),
        "anthropic",
        &server.uri(),
        &formatdoc! {r#"
            [daemon]
            enabled = true
            socket_path = "{socket_display}"
        "#},
    );
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("from ox_config")))
        .mount(&server)
        .await;

    // `OX_CONFIG` is allowed in daemon client mode, loads `[daemon]`, and is inherited by the
    // auto-started daemon.
    let mut env_run = isolated_ox_cmd(dir.path());
    env_run
        .env("OX_CONFIG", &env_config)
        .args(["run", "--daemon", "-p", "via env config"]);
    let out = run_blocking_output(env_run, "ox run --daemon with OX_CONFIG").await;
    assert!(
        out.status.success(),
        "OX_CONFIG daemon run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("from ox_config"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Passing `--config` explicitly on the CLI is still rejected even when `OX_CONFIG` is set.
    let mut cli_run = isolated_ox_cmd(dir.path());
    cli_run.env("OX_CONFIG", &env_config).args([
        "run",
        "--daemon",
        "--config",
        &env_config.display().to_string(),
        "-p",
        "via cli config",
    ]);
    let cli_out = run_blocking_output(cli_run, "ox run --daemon with CLI --config").await;
    assert!(
        !cli_out.status.success(),
        "CLI --config must still be rejected"
    );
    let stderr = String::from_utf8_lossy(&cli_out.stderr);
    assert!(
        stderr.contains("--config") && stderr.contains("--no-daemon"),
        "stderr={stderr}"
    );
}

#[tokio::test]
async fn auto_mode_routes_local_run_through_daemon_and_stays_standalone_in_ci_env_and_overrides() {
    let dir = TempDir::new().expect("tempdir");
    let server = MockServer::start().await;
    _ = write_xdg_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("auto-mode.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("auto mode ok")))
        .mount(&server)
        .await;

    // Under default `Auto` mode, `CI=true`, `OX_NO_DAEMON=1`, and standalone-only overrides
    // (`--no-session`, `--trust`) stay standalone without auto-starting the daemon.
    for (label, extra_env, extra_args) in [
        ("CI=true", Some(("CI", "true")), &[][..]),
        ("OX_NO_DAEMON=1", Some(("OX_NO_DAEMON", "1")), &[][..]),
        ("standalone --no-session", None, &["--no-session"][..]),
        ("standalone --trust", None, &["--trust"][..]),
    ] {
        let mut cmd = isolated_ox_cmd(dir.path());
        if let Some((key, val)) = extra_env {
            cmd.env(key, val);
        }
        cmd.args([
            "run",
            "--socket",
            &socket_path.display().to_string(),
            "-p",
            "standalone check",
        ])
        .args(extra_args);
        let out = run_blocking_output(cmd, "ox run standalone under auto").await;
        assert!(
            out.status.success(),
            "{label} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("auto mode ok"),
            "{label} stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let status = fetch_daemon_status(dir.path(), &socket_path).await;
        assert_eq!(
            status["running"],
            json!(false),
            "{label} must not start daemon"
        );
    }

    // `OX_NO_DAEMON=1` with `--detach` errors cleanly.
    let mut detach_blocked = isolated_ox_cmd(dir.path());
    detach_blocked.env("OX_NO_DAEMON", "1").args([
        "run",
        "--detach",
        "--socket",
        &socket_path.display().to_string(),
        "-p",
        "blocked detach",
    ]);
    let detach_out = run_blocking_output(detach_blocked, "ox run --detach with OX_NO_DAEMON").await;
    assert!(!detach_out.status.success());
    let detach_stderr = String::from_utf8_lossy(&detach_out.stderr);
    assert!(
        detach_stderr.contains("--detach") && detach_stderr.contains("OX_NO_DAEMON"),
        "stderr={detach_stderr}"
    );

    // `ox acp` stays standalone under default `Auto` mode without starting the daemon.
    exercise_standalone_acp_shutdown(dir.path(), &socket_path).await;
    let status_after_acp = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(
        status_after_acp["running"],
        json!(false),
        "ox acp must stay standalone under auto mode"
    );

    // Normal local `ox run` (without `--daemon`) auto-starts the daemon under default `Auto` mode.
    let mut auto_run = isolated_ox_cmd(dir.path());
    auto_run.args([
        "run",
        "--socket",
        &socket_path.display().to_string(),
        "-p",
        "auto daemon run",
    ]);
    let out = run_blocking_output(auto_run, "ox run default auto mode").await;
    assert!(
        out.status.success(),
        "auto run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("auto mode ok"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let status_after_auto = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(status_after_auto["running"], json!(true));
    assert_eq!(status_after_auto["status"]["autoStarted"], json!(true));
}

fn write_xdg_mock_config(root: &Path, wire: &str, base_url: &str, extra_toml: &str) -> PathBuf {
    let ox_config_dir = root.join("xdg_config").join("ox");
    std::fs::create_dir_all(&ox_config_dir).expect("create xdg_config/ox");
    let tmp_cfg = write_mock_config(root, wire, base_url, extra_toml);
    let target = ox_config_dir.join("config.toml");
    std::fs::rename(&tmp_cfg, &target).expect("move mock config into xdg_config/ox/config.toml");
    target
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
    previous_pid: u64,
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
    assert_ne!(
        after_restart["status"]["pid"].as_u64(),
        Some(previous_pid),
        "ox daemon restart must spawn a fresh daemon PID"
    );
    assert_eq!(after_restart["status"]["liveSessions"], json!(0));
}

async fn exercise_run_and_attach(workdir: &Path, socket_path: &Path) {
    let mut run_cmd = isolated_ox_cmd(workdir);
    run_cmd.args([
        "run",
        "--daemon",
        "--socket",
        &socket_path.display().to_string(),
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

async fn exercise_acp_daemon_bridge(workdir: &Path, socket_path: &Path) {
    let mut acp_cmd = isolated_ox_cmd(workdir);
    acp_cmd
        .args([
            "acp",
            "--daemon",
            "--socket",
            &socket_path.display().to_string(),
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

async fn exercise_standalone_acp_shutdown(workdir: &Path, socket_path: &Path) {
    let mut acp_cmd = isolated_ox_cmd(workdir);
    acp_cmd
        .args(["acp", "--socket", &socket_path.display().to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut child = acp_cmd.spawn().expect("spawn standalone ox acp");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "shutdown", "params": {} })
        )
        .expect("write shutdown");
        stdin.flush().expect("flush shutdown");
        let mut line = String::new();
        reader.read_line(&mut line).expect("read shutdown resp");
        let resp: Value = serde_json::from_str(&line).expect("parse shutdown resp");
        assert_eq!(resp["id"], json!(1));
        assert!(resp.get("error").is_none(), "unexpected error: {resp}");
        drop(stdin);
        let status = child.wait().expect("wait acp");
        assert!(status.success(), "acp exited with {status}");
    })
    .await
    .expect("acp task ok");
}
