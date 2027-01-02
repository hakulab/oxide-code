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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::Duration;

use indoc::{formatdoc, indoc};
use ox_daemon::{SessionInvokePluginCommandParams, SessionInvokePluginCommandResult};
use ox_protocol::plugin::PluginCommandOutputMode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{
    DaemonCleanupGuard, anthropic_text_sse, build_sibling_plugin, isolated_ox_cmd,
    run_blocking_output, sse_response, write_mock_config,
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

    // Smoke-check one conflicting flag per daemon client subcommand. The full flag matrix is
    // covered by unit tests in `ox::daemon::tests`.
    for (flag, args) in [
        ("--mode", &["acp", "--mode", "plan"][..]),
        ("--trust", &["run", "--daemon", "--trust", "-p", "hi"][..]),
    ] {
        let out = isolated_ox_cmd(dir.path())
            .args(args)
            .output()
            .expect("run daemon client command");
        assert!(!out.status.success(), "{args:?} must be rejected");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(flag) && stderr.contains("--no-daemon"),
            "args={args:?} stderr={stderr}"
        );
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
    let status_lines: Vec<&str> = text_running.lines().collect();
    assert!(
        status_lines.len() >= 6,
        "expected daemon status header lines, text={text_running}"
    );
    assert!(
        status_lines[0].starts_with("ox daemon: running"),
        "text={text_running}"
    );
    for (line, prefix) in status_lines[1..6].iter().zip([
        "  socket: ",
        "  version: ",
        "  uptime: ",
        "  clients: ",
        "  sessions: ",
    ]) {
        assert!(
            line.starts_with(prefix),
            "expected line starting with {prefix:?}, got {line:?}, text={text_running}"
        );
    }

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

    stop_isolated_daemon_gracefully(dir.path(), &socket_path).await;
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

    stop_isolated_daemon_gracefully(dir.path(), &socket_path).await;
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
async fn daemon_start_and_stop_logs_lifecycle_and_exits_global_plugins_cleanly() {
    ensure_global_plugins_built();

    let dir = TempDir::new().expect("tempdir");
    let extra_toml = indoc! {r#"
        [providers.openai_sub]
        wire = "openai"
        auth_plugin = "auth-openai"
    "#};
    let config_path = write_mock_config(dir.path(), "anthropic", "http://127.0.0.1:1", extra_toml);
    let socket_path = dir.path().join("lifecycle.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    start_isolated_daemon(dir.path(), &socket_path, &config_path, &["--no-session"]).await;

    let status = fetch_daemon_status(dir.path(), &socket_path).await;
    assert_eq!(status["running"], json!(true));

    stop_isolated_daemon_gracefully(dir.path(), &socket_path).await;

    let ox_log_path = dir.path().join("xdg_state/ox/logs/ox.log");
    let ox_log = std::fs::read_to_string(&ox_log_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", ox_log_path.display()));

    let global_plugins_line = ox_log
        .lines()
        .find(|line| line.contains("started global plugins"))
        .unwrap_or_else(|| panic!("expected `started global plugins` log line, got:\n{ox_log}"));
    for plugin in ["compaction", "schedule", "stats", "auth-openai"] {
        assert!(
            global_plugins_line.contains(plugin),
            "expected `{plugin}` in started global plugins line: {global_plugins_line}"
        );
    }

    assert!(
        ox_log.lines().any(|line| {
            line.contains("ox daemon started") && line.contains("pid=") && line.contains("socket=")
        }),
        "expected structured `ox daemon started` log with pid= and socket=, got:\n{ox_log}"
    );
    assert!(
        ox_log.lines().any(|line| {
            line.contains("ox daemon shutting down")
                && (line.contains("reason=rpc") || line.contains(r#"reason="rpc""#))
                && line.contains("force=false")
        }),
        "expected structured `ox daemon shutting down` log with reason=rpc and force=false, got:\n{ox_log}"
    );
    assert!(
        ox_log.contains("ox daemon stopped"),
        "expected `ox daemon stopped` log, got:\n{ox_log}"
    );
    assert!(
        !ox_log.contains("escalating to forced termination"),
        "global plugins must exit cleanly without forced-termination escalation:\n{ox_log}"
    );
    assert!(
        !ox_log.contains("plugin exited with non-zero status during shutdown"),
        "global plugins must exit cleanly without non-zero shutdown warnings:\n{ox_log}"
    );
    assert!(
        !ox_log.contains("SIGTERM"),
        "global plugins must exit cleanly without SIGTERM fallback:\n{ox_log}"
    );

    let daemon_log_path = dir.path().join("xdg_state/ox/daemon.log");
    assert!(
        daemon_log_path.exists(),
        "expected {} to exist",
        daemon_log_path.display()
    );
    let daemon_log = std::fs::read_to_string(&daemon_log_path).expect("read daemon.log");
    assert!(
        daemon_log.is_empty(),
        "expected daemon.log to be 0 bytes on clean startup/shutdown, got:\n{daemon_log}"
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
    assert_eq!(
        status["sessions"],
        json!([]),
        "non-detached `ox run --daemon` must close its live session on exit: {status}"
    );
    let canonical_workdir = std::fs::canonicalize(&workdir).expect("canonical workdir");
    let store = ox_core::session::SessionStore::open(dir.path().join("xdg_data/ox/sessions.db"))
        .expect("open persisted session db");
    let persisted = store
        .list_sessions(ox_core::session::SessionArchiveFilter::All)
        .expect("list persisted sessions");
    assert_eq!(
        persisted.len(),
        1,
        "expected one persisted session: {persisted:?}"
    );
    assert_eq!(
        persisted[0].working_dir,
        canonical_workdir.display().to_string(),
        "relative `-C .` must resolve to the caller's absolute workdir"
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

#[tokio::test]
async fn daemon_detached_goal_loop_completes_across_rounds_without_client() {
    ensure_goal_plugin_built();

    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    write_xdg_goal_config(
        dir.path(),
        indoc! {"
            cooldown_secs = 0
            max_rounds = 3
        "},
    );

    let round1_started = Arc::new(Notify::new());
    let (release_tx, release_rx) = mpsc::channel();
    let responder = DetachedGoalResponder {
        call_count: AtomicUsize::new(0),
        round1_started: Arc::clone(&round1_started),
        release_round1: Mutex::new(Some(release_rx)),
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(responder)
        .mount(&server)
        .await;

    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), "");
    let socket_path = dir.path().join("detached-goal.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    start_isolated_daemon(dir.path(), &socket_path, &config_path, &["--no-session"]).await;

    let mut client = connect_initialized_daemon(&socket_path).await;
    let sid = open_session_in_workdir(&mut client, &workdir).await;

    let goal_out = invoke_goal_command(&mut client, &sid, "Finish detached goal").await;
    assert_eq!(goal_out.mode, PluginCommandOutputMode::Prompt);
    assert!(goal_out.content.contains("Finish detached goal"));

    _ = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": goal_out.content }],
            }),
        )
        .await
        .expect("send session/prompt");

    tokio::time::timeout(Duration::from_secs(10), round1_started.notified())
        .await
        .expect("round 1 request did not reach mock LLM in time");

    client.detach(&sid).await.expect("daemon/detach");
    client
        .close_connection()
        .await
        .expect("close client connection");

    wait_until(
        Duration::from_secs(5),
        "detached session with activeStandingHooks == 1",
        || async {
            let status = fetch_daemon_status(dir.path(), &socket_path).await;
            let standing = status["status"]["activeStandingHooks"].as_u64();
            let detached = status["sessions"]
                .as_array()
                .and_then(|sessions| {
                    sessions
                        .iter()
                        .find(|s| s["sessionId"].as_str() == Some(sid.as_str()))
                })
                .and_then(|s| s["attachedClients"].as_u64())
                == Some(0);
            standing == Some(1) && detached
        },
    )
    .await;

    release_tx.send(()).expect("release round 1 gate");

    let goal_path = goal_state_path(dir.path(), &sid);
    wait_for_goal_status_and_idle_hooks(dir.path(), &socket_path, &goal_path, "completed", 15)
        .await;

    let final_state = read_goal_state_json(&goal_path).expect("persisted goal JSON");
    assert_eq!(final_state["status"], json!("completed"));
    assert_eq!(final_state["rounds_started"], json!(1));

    assert_detached_goal_requests(&server).await;
    stop_isolated_daemon_gracefully(dir.path(), &socket_path).await;
}

#[tokio::test]
async fn daemon_session_close_pauses_goal_and_restarted_daemon_idles_out_with_stale_goal() {
    ensure_goal_plugin_built();

    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    write_xdg_goal_config(
        dir.path(),
        indoc! {"
            cooldown_secs = 0
            max_rounds = 3
        "},
    );

    let server = MockServer::start().await;
    let config_path = write_mock_config(
        dir.path(),
        "anthropic",
        &server.uri(),
        indoc! {"
            [daemon]
            idle_timeout_secs = 1
        "},
    );
    let socket_path = dir.path().join("goal-lifecycle.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    exercise_session_close_pauses_goal(dir.path(), &workdir, &socket_path, &config_path).await;
    exercise_restarted_daemon_idles_with_stale_goal(
        dir.path(),
        &workdir,
        &socket_path,
        &config_path,
    )
    .await;
}

#[tokio::test]
async fn daemon_detached_session_receives_scheduled_wake_with_history() {
    ensure_schedule_plugin_built();

    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let session_db = dir.path().join("sessions.db");
    let session_db_str = session_db.display().to_string();
    let socket_path = dir.path().join("detached-schedule.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(SequenceTextResponder::new(&[
            "Initial detached answer.",
            "Scheduled wake handled.",
        ]))
        .mount(&server)
        .await;

    let config_path = write_mock_config(dir.path(), "anthropic", &server.uri(), "");
    start_isolated_daemon(
        dir.path(),
        &socket_path,
        &config_path,
        &["--session-db", &session_db_str],
    )
    .await;

    let sid = run_detached_prompt(
        dir.path(),
        &socket_path,
        &workdir,
        "Remember token ALPHA-42",
    )
    .await;

    wait_for_session_message_count(&session_db, &sid, 2, Duration::from_secs(10)).await;

    let mut client = connect_initialized_daemon(&socket_path).await;
    let schedule_out =
        invoke_schedule_command(&mut client, &sid, "add in 3s Follow up on ALPHA-42").await;
    let schedule_content = &schedule_out.content;
    assert!(
        schedule_content.contains("schedule-1"),
        "unexpected /schedule output: {schedule_content}"
    );
    let armed_status = client.status().await.expect("status after schedule add");
    assert_eq!(armed_status.active_standing_hooks, 1);
    assert_eq!(armed_status.live_sessions, 1);
    client
        .close_connection()
        .await
        .expect("close client connection");

    wait_for_session_message_count(&session_db, &sid, 4, Duration::from_secs(15)).await;
    wait_until(
        Duration::from_secs(5),
        "activeStandingHooks == 0 and liveSessions == 1 after one-shot schedule fires",
        || async {
            let status = fetch_daemon_status(dir.path(), &socket_path).await;
            status["status"]["activeStandingHooks"] == json!(0)
                && status["status"]["liveSessions"] == json!(1)
        },
    )
    .await;

    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(
        requests.len(),
        2,
        "expected initial detached turn followed by scheduled wake turn"
    );
    let wake_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        wake_body.contains("Remember token ALPHA-42")
            && wake_body.contains("Initial detached answer.")
            && wake_body.contains("Follow up on ALPHA-42"),
        "scheduled wake request must include prior history and scheduled prompt: {wake_body}"
    );

    let texts = read_persisted_session_texts(&session_db, &sid);
    assert_eq!(
        texts,
        vec![
            "Remember token ALPHA-42",
            "Initial detached answer.",
            "Follow up on ALPHA-42",
            "Scheduled wake handled.",
        ]
    );

    stop_isolated_daemon_gracefully(dir.path(), &socket_path).await;
}

#[tokio::test]
async fn daemon_restart_from_different_cwd_hydrates_stopped_session_and_idles_out() {
    ensure_schedule_plugin_built();

    let dir = TempDir::new().expect("tempdir");
    let workdir_a = dir.path().join("workspace_a");
    let workdir_b = dir.path().join("workspace_b");
    std::fs::create_dir_all(&workdir_a).expect("create workspace_a");
    std::fs::create_dir_all(&workdir_b).expect("create workspace_b");
    let session_db = dir.path().join("sessions.db");
    let socket_path = dir.path().join("hydrate-schedule.sock");
    let _cleanup = DaemonCleanupGuard {
        workdir: dir.path().to_path_buf(),
        socket_path: socket_path.clone(),
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(SequenceTextResponder::new(&[
            "First turn from workspace A.",
            "Hydrated turn after restart.",
        ]))
        .mount(&server)
        .await;

    let config_path = write_mock_config(
        dir.path(),
        "anthropic",
        &server.uri(),
        indoc! {"
            [daemon]
            idle_timeout_secs = 1
        "},
    );

    let sid = arm_schedule_in_workspace_and_stop(
        dir.path(),
        &workdir_a,
        &socket_path,
        &config_path,
        &session_db,
    )
    .await;

    restart_auto_daemon_in_other_cwd_and_verify_hydration(
        dir.path(),
        &workdir_b,
        &socket_path,
        &config_path,
        &session_db,
        &sid,
        &server,
    )
    .await;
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

    let detached_session_id =
        run_detached_prompt(workdir, socket_path, workdir, "detached turn").await;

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
    let socket = socket_path.display().to_string();
    let responses = run_acp_rpc_roundtrip(
        workdir,
        &["acp", "--daemon", "--socket", &socket],
        vec![
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {} }),
        ],
    )
    .await;
    assert_eq!(responses[0]["id"], json!(1));
    assert_eq!(responses[0]["result"]["protocolVersion"], json!(1));
    assert_eq!(responses[1]["id"], json!(2));
}

async fn exercise_standalone_acp_shutdown(workdir: &Path, socket_path: &Path) {
    let socket = socket_path.display().to_string();
    let responses = run_acp_rpc_roundtrip(
        workdir,
        &["acp", "--socket", &socket],
        vec![json!({ "jsonrpc": "2.0", "id": 1, "method": "shutdown", "params": {} })],
    )
    .await;
    let resp = &responses[0];
    assert_eq!(resp["id"], json!(1));
    assert!(resp.get("error").is_none(), "unexpected error: {resp}");
}

async fn run_acp_rpc_roundtrip(workdir: &Path, args: &[&str], requests: Vec<Value>) -> Vec<Value> {
    let mut acp_cmd = isolated_ox_cmd(workdir);
    acp_cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    tokio::task::spawn_blocking(move || {
        let mut child = acp_cmd.spawn().expect("spawn ox acp");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        let mut responses = Vec::with_capacity(requests.len());

        for req in requests {
            writeln!(stdin, "{req}").expect("write acp request");
            stdin.flush().expect("flush acp request");
            let mut line = String::new();
            reader.read_line(&mut line).expect("read acp response");
            responses.push(serde_json::from_str(&line).expect("parse acp response"));
        }
        drop(stdin);

        let status = child.wait().expect("wait ox acp");
        assert!(status.success(), "ox acp exited with {status}");
        responses
    })
    .await
    .expect("acp roundtrip task ok")
}

fn ensure_global_plugins_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        for name in [
            "ox-plugin-compaction",
            "ox-plugin-schedule",
            "ox-plugin-stats",
            "ox-plugin-auth-openai",
        ] {
            build_sibling_plugin(name);
        }
    });
}

fn ensure_goal_plugin_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| build_sibling_plugin("ox-plugin-goal"));
}

fn write_xdg_goal_config(root: &Path, contents: &str) {
    let ox_config_dir = root.join("xdg_config").join("ox");
    std::fs::create_dir_all(&ox_config_dir).expect("create xdg_config/ox");
    std::fs::write(ox_config_dir.join("goal.toml"), contents).expect("write goal.toml");
}

struct DetachedGoalResponder {
    call_count: AtomicUsize,
    round1_started: Arc<Notify>,
    release_round1: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Respond for DetachedGoalResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let idx = self.call_count.fetch_add(1, Ordering::AcqRel);
        match idx {
            0 => {
                self.round1_started.notify_one();
                if let Some(rx) = self.release_round1.lock().expect("lock gate").take() {
                    _ = rx.recv_timeout(Duration::from_secs(15));
                }
                sse_response(anthropic_text_sse("Completed round 1 implementation."))
            }
            1 => sse_response(anthropic_text_sse(
                r#"{"verdict": "continue", "reason": "Verification suite has not run yet.", "next_step": "Run the verification suite now."}"#,
            )),
            2 => sse_response(anthropic_text_sse("Verification suite passed.")),
            3 => sse_response(anthropic_text_sse(
                r#"{"verdict": "completed", "reason": "All checks verified complete."}"#,
            )),
            _ => ResponseTemplate::new(500).set_body_string("unexpected extra LLM request"),
        }
    }
}

async fn assert_detached_goal_requests(server: &MockServer) {
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(
        requests.len(),
        4,
        "expected round 1 -> verifier continue -> round 2 -> verifier completed"
    );
    assert!(String::from_utf8_lossy(&requests[0].body).contains("Finish detached goal"));
    let verifier_1 = String::from_utf8_lossy(&requests[1].body);
    assert!(
        verifier_1.contains("<goal>") && verifier_1.contains("Completed round 1 implementation."),
        "unexpected verifier 1 body: {verifier_1}"
    );
    assert!(String::from_utf8_lossy(&requests[2].body).contains("Run the verification suite now."));
    let verifier_2 = String::from_utf8_lossy(&requests[3].body);
    assert!(
        verifier_2.contains("<goal>") && verifier_2.contains("Verification suite passed."),
        "unexpected verifier 2 body: {verifier_2}"
    );
}

async fn exercise_session_close_pauses_goal(
    root: &Path,
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
) {
    start_isolated_daemon(root, socket_path, config_path, &["--no-session"]).await;

    let mut client = connect_initialized_daemon(socket_path).await;
    let sid = open_session_in_workdir(&mut client, workdir).await;
    _ = invoke_goal_command(&mut client, &sid, "Pause on session close").await;

    wait_until(
        Duration::from_secs(5),
        "activeStandingHooks == 1 after /goal start",
        || async {
            let status = fetch_daemon_status(root, socket_path).await;
            status["status"]["activeStandingHooks"] == json!(1)
        },
    )
    .await;

    let goal_path = goal_state_path(root, &sid);
    let active_state = read_goal_state_json(&goal_path).expect("active goal JSON");
    assert_eq!(active_state["status"], json!("active"));

    _ = client
        .session_close(&sid, false)
        .await
        .expect("session/close");
    wait_for_goal_status_and_idle_hooks(root, socket_path, &goal_path, "paused", 5).await;

    client
        .close_connection()
        .await
        .expect("close client connection");
    stop_isolated_daemon_gracefully(root, socket_path).await;
}

async fn exercise_restarted_daemon_idles_with_stale_goal(
    root: &Path,
    workdir: &Path,
    socket_path: &Path,
    config_path: &Path,
) {
    let stale_path = goal_state_path(root, "stale-crashed-session");
    std::fs::create_dir_all(stale_path.parent().expect("goals dir")).expect("create goals dir");
    let stale_goal = json!({
        "objective": "Stale goal left behind by a crashed daemon",
        "status": "active",
        "started_at_ms": jiff::Timestamp::now().as_millisecond(),
        "rounds_started": 1,
        "max_rounds": 3,
        "max_duration_secs": 3600,
        "cumulative_cost_usd": 0.0,
        "consecutive_errors": 0,
    });
    std::fs::write(
        &stale_path,
        serde_json::to_vec_pretty(&stale_goal).expect("serialize stale goal"),
    )
    .expect("write stale goal");

    let daemon_guard =
        spawn_auto_started_daemon(root, None, socket_path, config_path, &["--no-session"]);

    let mut client = ox_daemon::wait_for_daemon_connect(socket_path, Duration::from_secs(10))
        .await
        .expect("connect auto-started daemon");
    _ = client.initialize(None).await.expect("initialize client");

    // Workspace-scoped plugins initialize lazily on the first session in `workdir`.
    let sid = open_session_in_workdir(&mut client, workdir).await;
    let status_cmd = invoke_goal_command(&mut client, &sid, "status").await;
    let status_output = &status_cmd.content;
    assert!(
        status_output.contains("No goal is configured"),
        "unexpected /goal status output: {status_output}"
    );

    let daemon_status = client.status().await.expect("daemon/status");
    assert!(daemon_status.auto_started);
    assert_eq!(daemon_status.active_standing_hooks, 0);

    _ = client
        .session_close(&sid, false)
        .await
        .expect("close session on restarted daemon");
    client
        .close_connection()
        .await
        .expect("close client connection");

    let exit_status = daemon_guard
        .wait_for_clean_exit(Duration::from_secs(10))
        .await;
    assert!(
        exit_status.success(),
        "auto-started daemon exited with non-zero status: {exit_status}"
    );

    let stale_after = read_goal_state_json(&stale_path).expect("stale goal remains on disk");
    assert_eq!(stale_after["status"], json!("active"));
}

fn ensure_schedule_plugin_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| build_sibling_plugin("ox-plugin-schedule"));
}

async fn run_detached_prompt(
    root: &Path,
    socket_path: &Path,
    workdir: &Path,
    prompt: &str,
) -> String {
    let mut detach_cmd = isolated_ox_cmd(root);
    detach_cmd.args([
        "run",
        "--daemon",
        "--detach",
        "--socket",
        &socket_path.display().to_string(),
        "-C",
        &workdir.display().to_string(),
        "-p",
        prompt,
    ]);
    let detach_out = run_blocking_output(detach_cmd, "ox run --daemon --detach").await;
    let detach_stderr = String::from_utf8_lossy(&detach_out.stderr);
    assert!(
        detach_out.status.success(),
        "ox run --detach failed: stderr={detach_stderr}"
    );
    let sid = String::from_utf8_lossy(&detach_out.stdout)
        .trim()
        .to_owned();
    assert!(!sid.is_empty(), "expected detached session ID");
    sid
}

struct SequenceTextResponder {
    call_count: AtomicUsize,
    replies: Vec<String>,
}

impl SequenceTextResponder {
    fn new(replies: &[&str]) -> Self {
        Self {
            call_count: AtomicUsize::new(0),
            replies: replies.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

impl Respond for SequenceTextResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let idx = self.call_count.fetch_add(1, Ordering::AcqRel);
        if let Some(reply) = self.replies.get(idx) {
            sse_response(anthropic_text_sse(reply))
        } else {
            ResponseTemplate::new(500).set_body_string("unexpected extra LLM request")
        }
    }
}

async fn arm_schedule_in_workspace_and_stop(
    root: &Path,
    workdir_a: &Path,
    socket_path: &Path,
    config_path: &Path,
    session_db: &Path,
) -> String {
    let mut start_cmd = isolated_ox_cmd(root);
    start_cmd.current_dir(workdir_a).args([
        "daemon",
        "start",
        "--socket",
        &socket_path.display().to_string(),
        "--config",
        &config_path.display().to_string(),
        "--session-db",
        &session_db.display().to_string(),
    ]);
    let start_out = run_blocking_output(start_cmd, "ox daemon start in workdir_a").await;
    let start_stderr = String::from_utf8_lossy(&start_out.stderr);
    assert!(
        start_out.status.success(),
        "start in workdir_a failed: stderr={start_stderr}"
    );

    let mut client = connect_initialized_daemon(socket_path).await;
    let sid = open_session_in_workdir(&mut client, workdir_a).await;
    prompt_daemon_session(&mut client, &sid, "Context from workspace A: BRAVO-99").await;
    let schedule_out =
        invoke_schedule_command(&mut client, &sid, "add in 60s Wake after daemon restart").await;
    let schedule_content = &schedule_out.content;
    assert!(
        schedule_content.contains("schedule-1"),
        "unexpected /schedule output: {schedule_content}"
    );
    client
        .close_connection()
        .await
        .expect("close initial client");

    let canonical_a = std::fs::canonicalize(workdir_a).expect("canonicalize workdir_a");
    let schedule_file = root.join("xdg_state").join("ox").join("schedules.json");
    let mut persisted_schedules: Value = serde_json::from_str(
        &std::fs::read_to_string(&schedule_file).expect("read schedules.json"),
    )
    .expect("parse schedules.json");
    assert_eq!(
        persisted_schedules["schedules"][0]["workspace"],
        json!(canonical_a.display().to_string()),
        "schedule must record canonical session workspace: {persisted_schedules}"
    );

    stop_isolated_daemon_gracefully(root, socket_path).await;

    // Reset the one-shot fire time relative to post-stop wall clock (past `idle_timeout_secs`)
    // so the restarted daemon reliably observes `activeStandingHooks == 1` before firing.
    let fire_at_ms = jiff::Timestamp::now().as_millisecond() + 4_500;
    persisted_schedules["schedules"][0]["trigger"]["fire_at_ms"] = json!(fire_at_ms);
    persisted_schedules["schedules"][0]["next_fire_at_ms"] = json!(fire_at_ms);
    std::fs::write(
        &schedule_file,
        serde_json::to_vec_pretty(&persisted_schedules).expect("serialize schedules.json"),
    )
    .expect("update schedules.json");

    sid
}

async fn restart_auto_daemon_in_other_cwd_and_verify_hydration(
    root: &Path,
    workdir_b: &Path,
    socket_path: &Path,
    config_path: &Path,
    session_db: &Path,
    sid: &str,
    server: &MockServer,
) {
    let session_db_str = session_db.display().to_string();
    let daemon_guard = spawn_auto_started_daemon(
        root,
        Some(workdir_b),
        socket_path,
        config_path,
        &["--session-db", &session_db_str],
    );

    let mut restarted_client =
        ox_daemon::wait_for_daemon_connect(socket_path, Duration::from_secs(10))
            .await
            .expect("connect restarted daemon");
    let restarted_status = restarted_client.status().await.expect("restarted status");
    assert!(restarted_status.auto_started);
    assert_eq!(restarted_status.live_sessions, 0);
    assert_eq!(
        restarted_status.active_standing_hooks, 1,
        "global daemon schedule plugin must report armed schedule from workdir_a when started in workdir_b"
    );
    restarted_client
        .close_connection()
        .await
        .expect("close restarted client");

    wait_for_session_message_count(session_db, sid, 4, Duration::from_secs(15)).await;

    // Clean idle exit proves `liveSessions`, `activeStandingHooks`, and `attachedClients` all
    // stayed 0 for `idle_timeout_secs` after the hydrated turn auto-closed.
    let exit_status = daemon_guard
        .wait_for_clean_exit(Duration::from_secs(15))
        .await;
    assert!(
        exit_status.success(),
        "auto-started daemon exited with non-zero status: {exit_status}"
    );

    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(
        requests.len(),
        2,
        "expected initial turn plus hydrated scheduled turn"
    );
    let hydrated_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        hydrated_body.contains("Context from workspace A: BRAVO-99")
            && hydrated_body.contains("First turn from workspace A.")
            && hydrated_body.contains("Wake after daemon restart"),
        "hydrated request must include prior history and scheduled prompt: {hydrated_body}"
    );

    let texts = read_persisted_session_texts(session_db, sid);
    assert_eq!(
        texts,
        vec![
            "Context from workspace A: BRAVO-99",
            "First turn from workspace A.",
            "Wake after daemon restart",
            "Hydrated turn after restart.",
        ]
    );
}

fn spawn_auto_started_daemon(
    root: &Path,
    cwd: Option<&Path>,
    socket_path: &Path,
    config_path: &Path,
    extra_args: &[&str],
) -> ForegroundDaemonGuard {
    let mut auto_cmd = isolated_ox_cmd(root);
    if let Some(dir) = cwd {
        auto_cmd.current_dir(dir);
    }
    auto_cmd
        .args([
            "daemon",
            "start",
            "--foreground",
            "--auto-started",
            "--socket",
            &socket_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
        ])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ForegroundDaemonGuard::new(
        tokio::process::Command::from(auto_cmd)
            .spawn()
            .expect("spawn auto-started daemon"),
    )
}

struct ForegroundDaemonGuard {
    child: Option<tokio::process::Child>,
}

impl ForegroundDaemonGuard {
    fn new(child: tokio::process::Child) -> Self {
        Self { child: Some(child) }
    }

    async fn wait_for_clean_exit(mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("daemon child present");
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => panic!("failed waiting for auto-started daemon: {err}"),
            Err(_) => {
                self.child = Some(child);
                panic!("auto-started daemon did not exit within idle_timeout_secs");
            }
        }
    }
}

impl Drop for ForegroundDaemonGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        if let Some(pid) = child.id() {
            _ = std::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

async fn open_session_in_workdir(client: &mut ox_daemon::DaemonClient, workdir: &Path) -> String {
    let created = client
        .call(
            "session/new",
            json!({ "cwd": workdir.display().to_string() }),
        )
        .await
        .expect("session/new");
    created["sessionId"].as_str().expect("sessionId").to_owned()
}

async fn invoke_goal_command(
    client: &mut ox_daemon::DaemonClient,
    session_id: &str,
    args: &str,
) -> SessionInvokePluginCommandResult {
    invoke_plugin_command(client, session_id, "ox-plugin-goal", "goal", args).await
}

async fn invoke_schedule_command(
    client: &mut ox_daemon::DaemonClient,
    session_id: &str,
    args: &str,
) -> SessionInvokePluginCommandResult {
    invoke_plugin_command(client, session_id, "ox-plugin-schedule", "schedule", args).await
}

async fn invoke_plugin_command(
    client: &mut ox_daemon::DaemonClient,
    session_id: &str,
    plugin: &str,
    command: &str,
    args: &str,
) -> SessionInvokePluginCommandResult {
    let params = serde_json::to_value(SessionInvokePluginCommandParams {
        session_id: session_id.to_owned(),
        plugin: plugin.to_owned(),
        command: command.to_owned(),
        args: args.to_owned(),
        render: None,
    })
    .expect("serialize invoke plugin command params");
    client
        .call_typed(ox_daemon::SESSION_INVOKE_PLUGIN_COMMAND_METHOD, params)
        .await
        .unwrap_or_else(|err| panic!("invoke /{command} failed: {err}"))
}

async fn wait_for_session_message_count(
    session_db: &Path,
    session_id: &str,
    expected_count: usize,
    timeout: Duration,
) {
    let label = format!("session `{session_id}` message count >= {expected_count}");
    wait_until(timeout, &label, || async {
        let Ok(store) = ox_core::session::SessionStore::open(session_db) else {
            return false;
        };
        store
            .load_hydrated_active_messages(session_id)
            .is_ok_and(|msgs| msgs.len() >= expected_count)
    })
    .await;
}

fn read_persisted_session_texts(session_db: &Path, session_id: &str) -> Vec<String> {
    let store = ox_core::session::SessionStore::open(session_db).expect("open session db");
    store
        .load_hydrated_active_messages(session_id)
        .expect("load persisted session messages")
        .into_iter()
        .map(|msg| {
            msg.content
                .into_iter()
                .filter_map(|block| match block {
                    ox_core::message::ContentBlock::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<String>()
        })
        .collect()
}

fn goal_state_path(root: &Path, session_id: &str) -> PathBuf {
    root.join("xdg_state")
        .join("ox")
        .join("goals")
        .join(format!("{session_id}.json"))
}

async fn wait_for_goal_status_and_idle_hooks(
    root: &Path,
    socket_path: &Path,
    goal_path: &Path,
    expected_status: &str,
    timeout_secs: u64,
) {
    wait_until(
        Duration::from_secs(timeout_secs),
        "goal status transition and activeStandingHooks == 0",
        || async {
            let Some(state) = read_goal_state_json(goal_path) else {
                return false;
            };
            if state["status"] != json!(expected_status) {
                return false;
            }
            let status = fetch_daemon_status(root, socket_path).await;
            status["status"]["activeStandingHooks"] == json!(0)
        },
    )
    .await;
}

async fn wait_until<F, Fut>(timeout: Duration, label: &str, mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {label}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn read_goal_state_json(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

async fn stop_isolated_daemon_gracefully(workdir: &Path, socket_path: &Path) {
    let mut stop_cmd = isolated_ox_cmd(workdir);
    stop_cmd.args([
        "daemon",
        "stop",
        "--socket",
        &socket_path.display().to_string(),
    ]);
    let out = run_blocking_output(stop_cmd, "ox daemon stop").await;
    assert!(
        out.status.success(),
        "graceful daemon stop failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}
