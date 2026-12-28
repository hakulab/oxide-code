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

use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use crate::common::{
    DaemonCleanupGuard, anthropic_text_sse, isolated_ox_cmd, run_blocking_output, sse_response,
    write_mock_config,
};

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

    let restarted_pid = exercise_daemon_restart(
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
    assert!(
        !ox_sys::process::is_pid_alive(restarted_pid),
        "restarted daemon PID {restarted_pid} must be dead immediately after `ox daemon stop`"
    );

    let after_json = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(after_json["running"], json!(false));
}

#[tokio::test]
async fn daemon_stop_waits_until_daemon_and_slow_plugin_exit() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let shutdown_marker = dir.path().join("slow-plugin-shutdown.marker");
    let plugin_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join("mock_plugin.sh");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("plugin loaded")))
        .mount(&server)
        .await;

    let plugin = plugin_script.display();
    let marker = shutdown_marker.display();
    let extra_toml = formatdoc! {r#"
        [[plugins]]
        name = "slow-stop"
        command = ["sh", "{plugin}", "slow_shutdown", "{marker}"]
    "#};
    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), &extra_toml);
    let socket_path = dir.path().join("slow-plugin.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    start_isolated_daemon(
        dir.path(),
        &socket_path,
        &config_path,
        &["--no-session", "--trust"],
    )
    .await;

    // Trigger a session so the workspace plugin pool spawns `slow-stop`.
    _ = send_daemon_prompt(&socket_path, &workdir, false).await;

    let status = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(status["running"], json!(true));
    let daemon_pid = u32::try_from(status["status"]["pid"].as_u64().expect("daemon pid"))
        .expect("daemon pid fits in u32");
    assert!(
        !shutdown_marker.exists(),
        "slow plugin must not have shut down before `ox daemon stop`"
    );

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
    assert!(
        !ox_sys::process::is_pid_alive(daemon_pid),
        "daemon PID {daemon_pid} must be dead immediately after `ox daemon stop`"
    );
    assert!(
        shutdown_marker.exists(),
        "slow plugin shutdown must complete before `ox daemon stop` returns"
    );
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

#[tokio::test]
async fn ox_config_mismatch_falls_back_in_auto_mode_and_errors_when_forced() {
    let dir = TempDir::new().expect("tempdir");
    let server_a = MockServer::start().await;
    let server_b = MockServer::start().await;
    for (server, reply) in [
        (&server_a, "reply from server A"),
        (&server_b, "reply from server B"),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse_response(anthropic_text_sse(reply)))
            .mount(server)
            .await;
    }

    let (dir_a, dir_b, dir_c) = (
        dir.path().join("cfg_a"),
        dir.path().join("cfg_b"),
        dir.path().join("cfg_c"),
    );
    for d in [&dir_a, &dir_b, &dir_c] {
        std::fs::create_dir_all(d).expect("create cfg dir");
    }
    let config_a = write_mock_config(&dir_a, "anthropic", &server_a.uri(), "");
    let config_b = write_mock_config(&dir_b, "anthropic", &server_b.uri(), "");
    let config_c = write_mock_config(
        &dir_c,
        "anthropic",
        &server_b.uri(),
        indoc! {"
            [daemon]
            enabled = true
        "},
    );
    let socket_path = dir.path().join("mismatch.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    start_isolated_daemon(dir.path(), &socket_path, &config_a, &["--no-session"]).await;

    let canonical_a = std::fs::canonicalize(&config_a).expect("canonicalize config_a");
    let canonical_b = std::fs::canonicalize(&config_b).expect("canonicalize config_b");
    let status = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(
        status["status"]["configPath"],
        json!(canonical_a.display().to_string()),
        "daemon status must report canonical effective configPath: {status}"
    );

    // Matching `OX_CONFIG` routes through the running daemon.
    let matching = run_ox_with_env_config(
        dir.path(),
        &socket_path,
        &config_a,
        &["--daemon"],
        "matching",
    )
    .await;
    assert!(matching.status.success());
    assert!(String::from_utf8_lossy(&matching.stdout).contains("reply from server A"));

    // Differing `OX_CONFIG` in `Auto` mode warns on stderr and falls back to standalone.
    let auto_out =
        run_ox_with_env_config(dir.path(), &socket_path, &config_b, &[], "auto mismatch").await;
    assert!(auto_out.status.success());
    assert!(String::from_utf8_lossy(&auto_out.stdout).contains("reply from server B"));
    let auto_stderr = String::from_utf8_lossy(&auto_out.stderr);
    assert!(
        auto_stderr.contains(&canonical_a.display().to_string())
            && auto_stderr.contains(&canonical_b.display().to_string()),
        "auto mismatch warning should name both config paths, stderr={auto_stderr}"
    );

    // Differing `OX_CONFIG` under forced `--daemon` or `[daemon].enabled = true` errors strictly.
    for (cfg, extra) in [(&config_b, &["--daemon"][..]), (&config_c, &[][..])] {
        let out = run_ox_with_env_config(dir.path(), &socket_path, cfg, extra, "mismatch").await;
        assert!(!out.status.success(), "strict mismatch must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&canonical_a.display().to_string())
                && stderr.contains("ox daemon restart")
                && stderr.contains("--no-daemon"),
            "strict mismatch stderr={stderr}"
        );
    }
}

#[tokio::test]
async fn untrusted_session_restricts_trust_flag_daemon() {
    const MARKER: &str = "DAEMON_TRUST_BOUNDARY_MARKER_42";

    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    std::fs::write(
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
        .respond_with(sse_response(anthropic_text_sse("ok")))
        .mount(&server)
        .await;

    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("trust-boundary.sock");
    let session_db = dir.path().join("sessions.db");
    let session_db_str = session_db.display().to_string();
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    start_isolated_daemon(
        dir.path(),
        &socket_path,
        &config_path,
        &["--trust", "--session-db", &session_db_str],
    )
    .await;

    // 1. Session with `untrusted: true` must NOT load AGENTS.md or persist trusted.toml.
    let _untrusted_sid = send_daemon_prompt(&socket_path, &workdir, true).await;
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 1);
    assert!(!String::from_utf8_lossy(&requests[0].body).contains(MARKER));
    let trusted_toml = dir.path().join("xdg_state").join("ox").join("trusted.toml");
    assert!(!trusted_toml.exists());

    // 2. Session without `untrusted: true` against the `--trust` daemon DOES load AGENTS.md.
    let trusted_sid = send_daemon_prompt(&socket_path, &workdir, false).await;
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains(MARKER));

    // 3. `session/load` with `untrusted: true` rejects attaching to a live trusted session.
    let mut client = connect_initialized_daemon(&socket_path).await;
    let load_live_err = client
        .call(
            "session/load",
            json!({ "sessionId": trusted_sid, "cwd": workdir.display().to_string(), "untrusted": true }),
        )
        .await
        .expect_err("untrusted session/load must reject live trusted session");
    assert!(
        load_live_err
            .to_string()
            .contains("already running as trusted"),
        "unexpected error: {load_live_err}"
    );

    // 4. `session/fork` with `untrusted: true` enforces untrusted on the forked session.
    let forked = client
        .call(
            "session/fork",
            json!({ "sessionId": trusted_sid, "cwd": workdir.display().to_string(), "untrusted": true }),
        )
        .await
        .expect("session/fork untrusted");
    let forked_sid = forked["sessionId"].as_str().expect("forked sessionId");
    prompt_daemon_session(&mut client, forked_sid, "after fork").await;
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 3);
    assert!(!String::from_utf8_lossy(&requests[2].body).contains(MARKER));

    // 5. After closing the live trusted session, `session/load` with `untrusted: true` loads it
    // untrusted without AGENTS.md.
    _ = client
        .call("session/close", json!({ "sessionId": trusted_sid }))
        .await
        .expect("close trusted session");
    _ = client
        .call(
            "session/load",
            json!({ "sessionId": trusted_sid, "cwd": workdir.display().to_string(), "untrusted": true }),
        )
        .await
        .expect("session/load offline untrusted");
    prompt_daemon_session(&mut client, &trusted_sid, "after offline load").await;
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 4);
    assert!(!String::from_utf8_lossy(&requests[3].body).contains(MARKER));
    _ = client.close_connection().await;
}

async fn run_ox_with_env_config(
    workdir: &Path,
    socket_path: &Path,
    env_config: &Path,
    extra_args: &[&str],
    prompt: &str,
) -> std::process::Output {
    let mut cmd = isolated_ox_cmd(workdir);
    cmd.env("OX_CONFIG", env_config)
        .args(["run", "--socket", &socket_path.display().to_string()])
        .args(extra_args)
        .args(["-p", prompt]);
    run_blocking_output(cmd, "ox run with OX_CONFIG").await
}

async fn start_isolated_daemon(
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
    extra_args: &[&str],
) {
    let mut cmd = isolated_ox_cmd(workdir);
    cmd.args([
        "daemon",
        "start",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
    ])
    .args(extra_args);
    let out = run_blocking_output(cmd, "ox daemon start").await;
    assert!(
        out.status.success(),
        "start failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn connect_initialized_daemon(socket_path: &Path) -> ox_daemon::DaemonClient {
    let mut client = ox_daemon::DaemonClient::connect(socket_path)
        .await
        .expect("connect daemon");
    _ = client.initialize(None).await.expect("init");
    client
}

async fn prompt_daemon_session(client: &mut ox_daemon::DaemonClient, sid: &str, text: &str) {
    _ = client
        .call(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": text }],
            }),
        )
        .await
        .expect("session/prompt");
}

async fn send_daemon_prompt(socket_path: &Path, workdir: &Path, untrusted: bool) -> String {
    let mut client = connect_initialized_daemon(socket_path).await;
    let params = if untrusted {
        json!({ "cwd": workdir.display().to_string(), "untrusted": true })
    } else {
        json!({ "cwd": workdir.display().to_string() })
    };
    let created = client
        .call("session/new", params)
        .await
        .expect("session/new");
    let sid = created["sessionId"].as_str().expect("sessionId").to_owned();
    prompt_daemon_session(&mut client, &sid, "hello").await;
    _ = client.close_connection().await;
    sid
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
) -> u32 {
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
    let restarted_pid = after_restart["status"]["pid"]
        .as_u64()
        .expect("restarted daemon pid");
    assert_ne!(
        restarted_pid, previous_pid,
        "ox daemon restart must spawn a fresh daemon PID"
    );
    assert_eq!(after_restart["status"]["liveSessions"], json!(0));
    u32::try_from(restarted_pid).expect("restarted daemon pid fits in u32")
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
