use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use indoc::indoc;
use ox_core::client::ReasoningEffort;
use ox_core::permissions::SessionMode as PermissionMode;
use ox_core::test_support::TEST_MODEL;
use ox_daemon::{DaemonClient, DaemonFrame, DaemonMode, DaemonStatusResult};
use ox_jsonrpc::{LineReader, Notification, Request, Response, RpcError, write_message};
use ox_sys::socket::bind_private_unix_listener;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;

use super::client_target::{
    DaemonClientTarget, DaemonClientTargetRequest, DaemonMismatch, DaemonOverrideMode,
    detect_daemon_mismatch, resolve_daemon_client_target_with, resolve_daemon_mismatch,
    validate_daemon_client_overrides,
};
use super::headless::{DaemonStreamOutput, bridge_stdio_to_unix, run_headless_via_daemon};
use super::{
    format_uptime, load_daemon_and_attachment_config_from, resolve_attach_session_id,
    stop_daemon_with_timeout,
};
use crate::{
    DaemonFlags, ProviderArgs, RunArgs, RunSessionArgs, SessionStorageArgs, WorkspaceArgs,
};

#[tokio::test]
async fn stop_daemon_with_timeout_waits_for_pid_exit_after_socket_disconnect() {
    let dir = TempDir::new().expect("tempdir");
    let sock_pass = dir.path().join("pass.sock");
    let mut short_child = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn short child");
    let short_stdin = short_child.stdin.take().expect("short child stdin");
    let short_pid = short_child.id().expect("short child pid");
    let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel();
    let reaper = tokio::spawn(async move {
        _ = disconnect_rx.await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(short_stdin);
        _ = short_child.wait().await;
    });

    let server = spawn_mock_stop_daemon(sock_pass.clone(), short_pid, false, Some(disconnect_tx));
    let mut out = Vec::new();
    stop_daemon_with_timeout(&sock_pass, false, Duration::from_secs(2), &mut out)
        .await
        .expect("stop should succeed once PID exits");
    assert!(
        !ox_sys::process::is_pid_alive(short_pid),
        "reported PID {short_pid} must be dead when stop_daemon_with_timeout returns"
    );
    _ = server.await;
    _ = reaper.await;
}

#[tokio::test]
async fn stop_daemon_with_timeout_times_out_while_pid_remains_alive() {
    let dir = TempDir::new().expect("tempdir");
    let sock_timeout = dir.path().join("timeout.sock");
    let mut long_child = tokio::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn long child");
    let long_pid = long_child.id().expect("long child pid");

    let server = spawn_mock_stop_daemon(sock_timeout.clone(), long_pid, false, None);
    let mut out = Vec::new();
    let err = stop_daemon_with_timeout(&sock_timeout, false, Duration::from_millis(100), &mut out)
        .await
        .expect_err("stop must time out while PID remains alive");
    assert!(err.to_string().contains("timed out waiting for ox daemon"));
    _ = server.await;
    _ = long_child.start_kill();
    _ = long_child.wait().await;
}

#[tokio::test]
async fn stop_daemon_with_timeout_errors_when_socket_remains_live() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("stuck.sock");
    let server = spawn_mock_stop_daemon(sock_path.clone(), std::process::id(), true, None);

    let mut out = Vec::new();
    let err = stop_daemon_with_timeout(&sock_path, false, Duration::from_millis(80), &mut out)
        .await
        .expect_err("stuck daemon must time out");
    assert!(err.to_string().contains("timed out waiting for ox daemon"));
    server.abort();
}

#[test]
fn format_uptime_renders_human_readable_units() {
    assert_eq!(format_uptime(0), "0s");
    assert_eq!(format_uptime(45), "45s");
    assert_eq!(format_uptime(60), "1m");
    assert_eq!(format_uptime(192), "3m 12s");
    assert_eq!(format_uptime(3_600), "1h");
    assert_eq!(format_uptime(8_100), "2h 15m");
    assert_eq!(format_uptime(86_400), "1d");
    assert_eq!(format_uptime(187_200), "2d 4h");
}

#[tokio::test]
async fn resolve_attach_session_id_handles_explicit_zero_one_and_multiple_sessions() {
    // Explicit session ID returns `None` for CWD when absent from `list_sessions`.
    let (_dir, mut client, server) = mock_daemon_with_sessions(json!([])).await;
    let explicit = resolve_attach_session_id(&mut client, Some("explicit-id".into()))
        .await
        .expect("explicit session id");
    assert_eq!(explicit, ("explicit-id".to_owned(), None));
    server.abort();

    // Zero live sessions fails with actionable guidance.
    let (_dir, mut client, server) = mock_daemon_with_sessions(json!([])).await;
    let empty_err = resolve_attach_session_id(&mut client, None)
        .await
        .expect_err("zero live sessions must fail");
    assert!(empty_err.to_string().contains("no live daemon sessions"));
    server.abort();

    // Single live session auto-selects its session ID and CWD, and an explicit ID resolves its CWD.
    let one_session = json!([{
        "sessionId": "solo-session",
        "state": "idle",
        "cwd": "/tmp/work",
        "model": TEST_MODEL,
        "mode": "manual",
        "attachedClients": 0,
        "title": "Solo task",
        "latestSeq": 1
    }]);
    let (_dir, mut client, server) = mock_daemon_with_sessions(one_session.clone()).await;
    let selected = resolve_attach_session_id(&mut client, None)
        .await
        .expect("single live session auto-selects");
    assert_eq!(
        selected,
        ("solo-session".to_owned(), Some(PathBuf::from("/tmp/work")))
    );
    server.abort();

    let (_dir, mut client, server) = mock_daemon_with_sessions(one_session).await;
    let explicit_with_cwd = resolve_attach_session_id(&mut client, Some("solo-session".into()))
        .await
        .expect("explicit session id resolves cwd");
    assert_eq!(
        explicit_with_cwd,
        ("solo-session".to_owned(), Some(PathBuf::from("/tmp/work")))
    );
    server.abort();

    // Multiple live sessions fails and lists each candidate with instructions.
    let many_sessions = json!([
        {
            "sessionId": "session-1",
            "state": "idle",
            "cwd": "/tmp/alpha",
            "model": TEST_MODEL,
            "mode": "manual",
            "attachedClients": 0,
            "title": "First",
            "latestSeq": 2
        },
        {
            "sessionId": "session-2",
            "state": "running",
            "cwd": "/tmp/beta",
            "model": TEST_MODEL,
            "mode": "plan",
            "attachedClients": 1,
            "title": null,
            "latestSeq": 5
        }
    ]);
    let (_dir, mut client, server) = mock_daemon_with_sessions(many_sessions).await;
    let many_err = resolve_attach_session_id(&mut client, None)
        .await
        .expect_err("multiple live sessions must fail");
    let msg = many_err.to_string();
    assert!(msg.contains("ox attach <session-id>"), "{msg}");
    assert!(msg.contains("session-1 [idle] /tmp/alpha (First)"), "{msg}");
    assert!(
        msg.contains("session-2 [running] /tmp/beta ((untitled))"),
        "{msg}"
    );
    server.abort();
}

#[test]
fn load_daemon_and_attachment_config_reads_config_d_without_config_toml() {
    let dir = TempDir::new().expect("tempdir");
    let config_d = dir.path().join("config.d");
    std::fs::create_dir_all(&config_d).expect("create config.d");
    std::fs::write(
        config_d.join("10-daemon.toml"),
        indoc! {r#"
            [daemon]
            enabled = true
            socket_path = "/tmp/custom-ox.sock"

            [attachments]
            max_bytes = 2048
        "#},
    )
    .expect("write drop-in config");

    let missing_config_toml = dir.path().join("config.toml");
    let (daemon_cfg, max_bytes) =
        load_daemon_and_attachment_config_from(None, Some(missing_config_toml))
            .expect("load config.d drop-in");
    assert_eq!(daemon_cfg.enabled, DaemonMode::Enabled);
    assert_eq!(
        daemon_cfg.socket_path,
        Some(PathBuf::from("/tmp/custom-ox.sock"))
    );
    assert_eq!(max_bytes, 2048);
}

#[test]
fn resolve_daemon_client_target_auto_mode_handles_local_ci_env_acp_and_overrides() {
    let dir = TempDir::new().expect("tempdir");
    let sock = dir.path().join("d.sock");
    let flags = DaemonFlags {
        socket: Some(sock.clone()),
        ..DaemonFlags::default()
    };
    let ws = WorkspaceArgs::default();

    let resolve = |mode, workspace: &WorkspaceArgs, env_pair: Option<(&str, &str)>| {
        resolve_target(&flags, false, workspace, mode, None, env_pair).expect("auto mode resolves")
    };

    assert_eq!(
        resolve(DaemonOverrideMode::Chat, &ws, None)
            .expect("chat auto enables daemon")
            .socket_path,
        sock
    );
    assert_eq!(
        resolve(DaemonOverrideMode::Run, &ws, None)
            .expect("run auto enables daemon")
            .socket_path,
        sock
    );
    assert!(resolve(DaemonOverrideMode::AcpBridge, &ws, None).is_none());
    assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("CI", "true"))).is_none());
    assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("OX_NO_DAEMON", "1"))).is_none());
    assert!(resolve(DaemonOverrideMode::Run, &ws, Some(("OX_NO_DAEMON", "0"))).is_some());

    let standalone_ws = WorkspaceArgs {
        trust: true,
        ..WorkspaceArgs::default()
    };
    assert!(resolve(DaemonOverrideMode::Run, &standalone_ws, None).is_none());
}

#[test]
fn resolve_daemon_client_target_enforces_explicit_flags_and_disabled_config_precedence() {
    let dir = TempDir::new().expect("tempdir");
    let sock = dir.path().join("d.sock");
    let base_flags = DaemonFlags {
        socket: Some(sock.clone()),
        ..DaemonFlags::default()
    };
    let force_flags = DaemonFlags {
        daemon: true,
        no_daemon: false,
        socket: Some(sock),
    };
    let ws = WorkspaceArgs::default();
    let standalone_ws = WorkspaceArgs {
        trust: true,
        ..WorkspaceArgs::default()
    };

    // Explicit `--daemon` overrides `OX_NO_DAEMON=1` and errors strictly on incompatible overrides.
    let forced = resolve_target(
        &force_flags,
        false,
        &ws,
        DaemonOverrideMode::AcpBridge,
        None,
        Some(("OX_NO_DAEMON", "1")),
    )
    .expect("explicit --daemon overrides OX_NO_DAEMON");
    assert!(forced.is_some());

    assert!(
        resolve_target(
            &force_flags,
            false,
            &standalone_ws,
            DaemonOverrideMode::Run,
            None,
            None,
        )
        .is_err()
    );

    // Explicit `[daemon].enabled = false` stays standalone, while `--detach` forces the daemon.
    let disabled_cfg = dir.path().join("disabled.toml");
    std::fs::write(
        &disabled_cfg,
        indoc! {"
            [daemon]
            enabled = false
        "},
    )
    .expect("write disabled cfg");
    let disabled_res = resolve_target(
        &base_flags,
        false,
        &ws,
        DaemonOverrideMode::Run,
        Some(disabled_cfg.clone()),
        None,
    )
    .expect("disabled cfg resolves");
    assert!(disabled_res.is_none());

    let detach_forced = resolve_target(
        &base_flags,
        true,
        &ws,
        DaemonOverrideMode::Run,
        Some(disabled_cfg),
        None,
    )
    .expect("--detach forces daemon");
    assert!(detach_forced.is_some());
}

#[test]
fn resolve_daemon_client_target_enabled_mode_and_no_daemon_flag_precedence() {
    let dir = TempDir::new().expect("tempdir");
    let sock = dir.path().join("d.sock");
    let enabled_cfg = dir.path().join("enabled.toml");
    std::fs::write(
        &enabled_cfg,
        indoc! {"
            [daemon]
            enabled = true
        "},
    )
    .expect("write enabled cfg");
    let base_flags = DaemonFlags {
        socket: Some(sock.clone()),
        ..DaemonFlags::default()
    };
    let no_daemon_flags = DaemonFlags {
        no_daemon: true,
        socket: Some(sock),
        ..DaemonFlags::default()
    };
    let ws = WorkspaceArgs::default();
    let standalone_ws = WorkspaceArgs {
        trust: true,
        ..WorkspaceArgs::default()
    };

    // Explicit `[daemon].enabled = true` keeps daemon enabled in CI and ACP bridge mode, and
    // rejects incompatible overrides strictly.
    let ci_enabled = resolve_target(
        &base_flags,
        false,
        &ws,
        DaemonOverrideMode::Run,
        Some(enabled_cfg.clone()),
        Some(("CI", "true")),
    )
    .expect("enabled mode in CI resolves");
    assert!(ci_enabled.is_some());

    let acp_enabled = resolve_target(
        &base_flags,
        false,
        &ws,
        DaemonOverrideMode::AcpBridge,
        Some(enabled_cfg.clone()),
        None,
    )
    .expect("enabled mode for ACP resolves");
    assert!(acp_enabled.is_some());

    assert!(
        resolve_target(
            &base_flags,
            false,
            &standalone_ws,
            DaemonOverrideMode::Run,
            Some(enabled_cfg.clone()),
            None,
        )
        .is_err()
    );

    // Explicit `--no-daemon` disables daemon under both Auto and Enabled.
    for cfg in [None, Some(enabled_cfg)] {
        let opted_out = resolve_target(
            &no_daemon_flags,
            false,
            &ws,
            DaemonOverrideMode::Run,
            cfg,
            None,
        )
        .expect("--no-daemon resolves");
        assert!(opted_out.is_none());
    }
}

#[test]
fn resolve_daemon_client_target_reports_distinct_detach_errors_for_flag_and_env() {
    let ws = WorkspaceArgs::default();

    let cases = [
        (
            "--no-daemon only",
            true,
            None,
            "--detach cannot be used with --no-daemon",
            "OX_NO_DAEMON",
        ),
        (
            "OX_NO_DAEMON only",
            false,
            Some("1"),
            "OX_NO_DAEMON",
            "--detach cannot be used with --no-daemon",
        ),
        (
            "--no-daemon overrides OX_NO_DAEMON",
            true,
            Some("1"),
            "--detach cannot be used with --no-daemon",
            "OX_NO_DAEMON",
        ),
    ];

    for (label, no_daemon, env_val, expected, forbidden) in cases {
        let flags = DaemonFlags {
            no_daemon,
            ..DaemonFlags::default()
        };
        let Err(err) = resolve_target(
            &flags,
            true,
            &ws,
            DaemonOverrideMode::Run,
            None,
            env_val.map(|v| ("OX_NO_DAEMON", v)),
        ) else {
            panic!("case `{label}`: --detach with disabled daemon must error");
        };
        let msg = err.to_string();
        assert!(
            msg.contains(expected),
            "case `{label}`: expected `{expected}` in `{msg}`"
        );
        assert!(
            !msg.contains(forbidden),
            "case `{label}`: unexpected `{forbidden}` in `{msg}`"
        );
    }
}

#[test]
fn validate_daemon_client_overrides_enforces_run_and_acp_bridge_rules() {
    let storage = SessionStorageArgs::default();
    let mut ws = WorkspaceArgs {
        provider: ProviderArgs {
            model: Some("fast".to_owned()),
            ..ProviderArgs::default()
        },
        cwd: Some(PathBuf::from("/tmp")),
        max_turns: None,
        trust: false,
        mode: Some(PermissionMode::Plan),
    };
    validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::Run)
        .expect("run mode allows cwd, model, and mode");

    let acp_err =
        validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::AcpBridge)
            .expect_err("acp bridge rejects cwd, model, and mode");
    let acp_msg = acp_err.to_string();
    assert!(acp_msg.contains("--cwd"));
    assert!(acp_msg.contains("--model"));
    assert!(acp_msg.contains("--mode"));

    ws.provider.no_profile = true;
    let no_profile_err =
        validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::Run)
            .expect_err("daemon mode rejects --no-profile");
    assert!(no_profile_err.to_string().contains("--no-profile"));
    ws.provider.no_profile = false;

    // `--trust` is rejected in run, chat, and ACP bridge modes to avoid widening daemon trust.
    ws.trust = true;
    for mode in [
        DaemonOverrideMode::Run,
        DaemonOverrideMode::Chat,
        DaemonOverrideMode::AcpBridge,
    ] {
        let err = validate_daemon_client_overrides(&ws, &storage, false, mode)
            .expect_err("daemon client mode must reject --trust");
        let msg = err.to_string();
        assert!(msg.contains("--trust"), "{msg}");
        assert!(msg.contains("trusted.toml"), "{msg}");
        assert!(msg.contains("--no-daemon"), "{msg}");
    }
    ws.trust = false;

    // `OX_CONFIG` (`config_from_cli == false`) is allowed while CLI `--config`, `--session-db`,
    // and `--no-session` are daemon-startup-only flags.
    let mut cfg_ws = WorkspaceArgs::default();
    cfg_ws.provider.config = Some(PathBuf::from("/tmp/ox.toml"));
    for mode in [
        DaemonOverrideMode::Run,
        DaemonOverrideMode::Chat,
        DaemonOverrideMode::AcpBridge,
    ] {
        validate_daemon_client_overrides(&cfg_ws, &storage, false, mode)
            .expect("OX_CONFIG env var must be allowed in daemon client mode");
    }

    let custom_storage = SessionStorageArgs {
        no_session: true,
        session_db: Some(PathBuf::from("/tmp/sessions.db")),
    };
    for mode in [
        DaemonOverrideMode::Run,
        DaemonOverrideMode::Chat,
        DaemonOverrideMode::AcpBridge,
    ] {
        let err = validate_daemon_client_overrides(&cfg_ws, &custom_storage, true, mode)
            .expect_err("daemon client mode must reject startup-only overrides");
        let msg = err.to_string();
        assert!(msg.contains("--config"), "{msg}");
        assert!(msg.contains("--session-db"), "{msg}");
        assert!(msg.contains("--no-session"), "{msg}");
        assert!(msg.contains("ox daemon start"), "{msg}");
    }

    ws.provider.profile = Some("reviewer".to_owned());
    ws.max_turns = Some(5);
    let run_err = validate_daemon_client_overrides(&ws, &storage, false, DaemonOverrideMode::Run)
        .expect_err("run mode rejects profile and max-turns");
    let run_msg = run_err.to_string();
    assert!(run_msg.contains("--profile"));
    assert!(run_msg.contains("--max-turns"));
}

#[tokio::test]
async fn resolve_daemon_mismatch_restarts_idle_daemon_on_version_or_exe_mismatch() {
    let cases = [
        (
            "version mismatch",
            "0.1.0",
            Some("/nix/store/aaa-oxide-code-0.1.0/bin/ox"),
            "0.2.0",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
            "v0.1.0",
        ),
        (
            "nix store exe mismatch with same version",
            "0.2.0",
            Some("/nix/store/aaa-oxide-code-0.2.0/bin/ox"),
            "0.2.0",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
        ),
    ];

    for (label, daemon_ver, daemon_exe, client_ver, client_exe, expected_stderr) in cases {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("idle-mismatch.sock");
        let status = json!({
            "pid": std::process::id(),
            "version": daemon_ver,
            "exePath": daemon_exe,
            "socketPath": sock_path.display().to_string(),
            "startedAt": "2026-01-01T00:00:00Z",
            "uptimeSecs": 5,
            "autoStarted": true,
            "attachedClients": 0,
            "liveSessions": 0,
            "activeStandingHooks": 0,
        });
        let (shutdown_called, server) =
            spawn_mock_mismatch_daemon(&sock_path, status, MockShutdownBehavior::AcceptAndStop);
        let mut stderr = Vec::new();

        let keep_daemon = resolve_daemon_mismatch(
            &sock_path,
            None,
            client_ver,
            Some(Path::new(client_exe)),
            false,
            Duration::from_secs(2),
            &mut stderr,
        )
        .await
        .expect("idle mismatch resolves by restarting daemon");

        assert!(keep_daemon, "case `{label}` must stay in daemon mode");
        assert!(
            shutdown_called.load(std::sync::atomic::Ordering::Acquire),
            "case `{label}` must stop the stale idle daemon"
        );
        let err_out = String::from_utf8(stderr).expect("utf8 stderr");
        assert!(
            err_out.contains("restarting idle ox daemon") && err_out.contains(expected_stderr),
            "case `{label}` stderr={err_out}"
        );
        _ = server.await;
    }
}

#[tokio::test]
async fn resolve_daemon_mismatch_preserves_active_sessions_on_version_or_exe_mismatch() {
    let cases = [
        (
            "version mismatch",
            "0.1.0",
            "/nix/store/aaa-oxide-code-0.1.0/bin/ox",
            "0.2.0",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
            "v0.1.0",
        ),
        (
            "nix store exe mismatch with same version",
            "0.2.0",
            "/nix/store/aaa-oxide-code-0.2.0/bin/ox",
            "0.2.0",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
            "/nix/store/bbb-oxide-code-0.2.0/bin/ox",
        ),
    ];

    for (label, daemon_ver, daemon_exe, client_ver, client_exe, expected_detail) in cases {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("active-mismatch.sock");
        let status = json!({
            "pid": std::process::id(),
            "version": daemon_ver,
            "exePath": daemon_exe,
            "socketPath": sock_path.display().to_string(),
            "startedAt": "2026-01-01T00:00:00Z",
            "uptimeSecs": 30,
            "autoStarted": false,
            "attachedClients": 1,
            "liveSessions": 2,
            "activeStandingHooks": 0,
        });
        let (shutdown_called, server) =
            spawn_mock_mismatch_daemon(&sock_path, status, MockShutdownBehavior::AcceptAndStop);

        let mut auto_stderr = Vec::new();
        let keep_auto = resolve_daemon_mismatch(
            &sock_path,
            None,
            client_ver,
            Some(Path::new(client_exe)),
            false,
            Duration::from_secs(2),
            &mut auto_stderr,
        )
        .await
        .expect("auto mode falls back to standalone");

        assert!(
            !keep_auto,
            "case `{label}`: auto mode must fall back to standalone"
        );
        assert!(
            !shutdown_called.load(std::sync::atomic::Ordering::Acquire),
            "case `{label}`: auto mode must not stop a daemon with active sessions"
        );
        let auto_out = String::from_utf8(auto_stderr).expect("utf8 stderr");
        assert!(
            auto_out.contains("2 active sessions")
                && auto_out.contains(expected_detail)
                && auto_out.contains("ox daemon restart"),
            "case `{label}` auto stderr={auto_out}"
        );

        let mut strict_stderr = Vec::new();
        let strict_err = resolve_daemon_mismatch(
            &sock_path,
            None,
            client_ver,
            Some(Path::new(client_exe)),
            true,
            Duration::from_secs(2),
            &mut strict_stderr,
        )
        .await
        .expect_err("strict mode must reject stale daemon with active sessions");

        assert!(
            !shutdown_called.load(std::sync::atomic::Ordering::Acquire),
            "case `{label}`: strict mode must not stop a daemon with active sessions"
        );
        let strict_msg = strict_err.to_string();
        assert!(
            strict_msg.contains("2 active sessions")
                && strict_msg.contains(expected_detail)
                && strict_msg.contains("ox daemon restart")
                && strict_msg.contains("--no-daemon"),
            "case `{label}` strict error={strict_msg}"
        );

        server.abort();
    }
}

#[tokio::test]
async fn resolve_daemon_mismatch_falls_back_when_only_if_idle_shutdown_is_refused() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("raced-active.sock");
    let status = json!({
        "pid": std::process::id(),
        "version": "0.1.0",
        "exePath": "/nix/store/aaa-oxide-code-0.1.0/bin/ox",
        "socketPath": sock_path.display().to_string(),
        "startedAt": "2026-01-01T00:00:00Z",
        "uptimeSecs": 10,
        "autoStarted": true,
        "attachedClients": 0,
        "liveSessions": 0,
        "activeStandingHooks": 0,
    });
    let (shutdown_called, server) =
        spawn_mock_mismatch_daemon(&sock_path, status, MockShutdownBehavior::RefuseBusy(1));

    let mut auto_stderr = Vec::new();
    let keep_auto = resolve_daemon_mismatch(
        &sock_path,
        None,
        "0.2.0",
        Some(Path::new("/nix/store/bbb-oxide-code-0.2.0/bin/ox")),
        false,
        Duration::from_secs(2),
        &mut auto_stderr,
    )
    .await
    .expect("refused only_if_idle falls back to standalone in auto mode");

    assert!(!keep_auto);
    assert!(shutdown_called.load(std::sync::atomic::Ordering::Acquire));
    let auto_out = String::from_utf8(auto_stderr).expect("utf8 stderr");
    assert!(
        auto_out.contains("1 active session") && auto_out.contains("ox daemon restart"),
        "auto stderr={auto_out}"
    );

    let mut strict_stderr = Vec::new();
    let strict_err = resolve_daemon_mismatch(
        &sock_path,
        None,
        "0.2.0",
        Some(Path::new("/nix/store/bbb-oxide-code-0.2.0/bin/ox")),
        true,
        Duration::from_secs(2),
        &mut strict_stderr,
    )
    .await
    .expect_err("refused only_if_idle errors in strict mode");
    let strict_msg = strict_err.to_string();
    assert!(
        strict_msg.contains("1 active session")
            && strict_msg.contains("ox daemon restart")
            && strict_msg.contains("--no-daemon"),
        "strict error={strict_msg}"
    );

    server.abort();
}

#[tokio::test]
async fn resolve_daemon_mismatch_handles_idle_stop_timeout_in_auto_and_strict_modes() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("stuck-mismatch.sock");
    let status = json!({
        "pid": std::process::id(),
        "version": "0.1.0",
        "exePath": "/nix/store/aaa-oxide-code-0.1.0/bin/ox",
        "socketPath": sock_path.display().to_string(),
        "startedAt": "2026-01-01T00:00:00Z",
        "uptimeSecs": 10,
        "autoStarted": true,
        "attachedClients": 0,
        "liveSessions": 0,
        "activeStandingHooks": 0,
    });
    let (_shutdown_called, server) =
        spawn_mock_mismatch_daemon(&sock_path, status, MockShutdownBehavior::AcceptButStayAlive);

    let mut auto_stderr = Vec::new();
    let keep_auto = resolve_daemon_mismatch(
        &sock_path,
        None,
        "0.2.0",
        Some(Path::new("/nix/store/bbb-oxide-code-0.2.0/bin/ox")),
        false,
        Duration::from_millis(80),
        &mut auto_stderr,
    )
    .await
    .expect("auto mode falls back to standalone on stop timeout");

    assert!(!keep_auto);
    let auto_out = String::from_utf8(auto_stderr).expect("utf8 stderr");
    assert!(
        auto_out.contains("automatic restart failed") && auto_out.contains("timed out"),
        "auto stderr={auto_out}"
    );

    let mut strict_stderr = Vec::new();
    let strict_err = resolve_daemon_mismatch(
        &sock_path,
        None,
        "0.2.0",
        Some(Path::new("/nix/store/bbb-oxide-code-0.2.0/bin/ox")),
        true,
        Duration::from_millis(80),
        &mut strict_stderr,
    )
    .await
    .expect_err("strict mode must error on stop timeout");
    let strict_msg = strict_err.to_string();
    assert!(
        strict_msg.contains("automatic restart failed") && strict_msg.contains("timed out"),
        "strict error={strict_msg}"
    );

    server.abort();
}

#[tokio::test]
async fn resolve_daemon_mismatch_treats_transient_status_eof_on_stopped_daemon_as_ok() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("eof-shutdown.sock");
    let (listener, guard) = bind_private_unix_listener(&sock_path).expect("bind mock daemon");
    let server = tokio::spawn(async move {
        let _socket_guard = guard;
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
        drop(listener);
    });

    let mut stderr = Vec::new();
    let keep_daemon = resolve_daemon_mismatch(
        &sock_path,
        None,
        "0.2.0",
        Some(Path::new("/nix/store/bbb-oxide-code-0.2.0/bin/ox")),
        true,
        Duration::from_secs(2),
        &mut stderr,
    )
    .await
    .expect("transient status EOF on exiting daemon must succeed");

    assert!(keep_daemon);
    assert_eq!(String::from_utf8(stderr).expect("utf8 stderr"), "");
    _ = server.await;
}

#[test]
fn detect_daemon_mismatch_handles_version_exe_config_and_legacy_status() {
    let dir = TempDir::new().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize tempdir");
    let config_a = root.join("config-a.toml");
    let config_b = root.join("config-b.toml");
    let base_exe = PathBuf::from("/nix/store/aaa-oxide-code-0.2.0/bin/ox");
    let upgraded_exe = PathBuf::from("/nix/store/bbb-oxide-code-0.2.0/bin/ox");
    let base_status = DaemonStatusResult {
        pid: 1000,
        version: "0.2.0".to_owned(),
        exe_path: Some(base_exe.display().to_string()),
        socket_path: root.join("daemon.sock").display().to_string(),
        started_at: "2026-01-01T00:00:00Z".to_owned(),
        uptime_secs: 10,
        auto_started: true,
        attached_clients: 0,
        live_sessions: 0,
        active_standing_hooks: 0,
        config_path: Some(config_a.display().to_string()),
    };

    assert_eq!(
        detect_daemon_mismatch(&base_status, None, "0.2.0", Some(&base_exe)),
        None,
        "matching version and binary path must not mismatch"
    );

    let legacy_status = DaemonStatusResult {
        exe_path: None,
        ..base_status.clone()
    };
    assert_eq!(
        detect_daemon_mismatch(&legacy_status, None, "0.2.0", Some(&upgraded_exe)),
        None,
        "older daemon without exe_path must not mismatch when version matches"
    );

    let version_mismatch = detect_daemon_mismatch(&base_status, None, "0.3.0", Some(&upgraded_exe));
    assert_eq!(
        version_mismatch,
        Some(DaemonMismatch::Version {
            daemon_version: "0.2.0".to_owned(),
            client_version: "0.3.0".to_owned(),
        })
    );

    let legacy_empty_version = DaemonStatusResult {
        version: String::new(),
        exe_path: None,
        ..base_status.clone()
    };
    assert_eq!(
        detect_daemon_mismatch(&legacy_empty_version, None, "0.3.0", Some(&upgraded_exe)),
        Some(DaemonMismatch::Version {
            daemon_version: String::new(),
            client_version: "0.3.0".to_owned(),
        })
    );

    let exe_mismatch = detect_daemon_mismatch(&base_status, None, "0.2.0", Some(&upgraded_exe));
    assert_eq!(
        exe_mismatch,
        Some(DaemonMismatch::Executable {
            daemon_exe: base_exe.clone(),
            client_exe: upgraded_exe.clone(),
        })
    );

    let cfg_mismatch =
        detect_daemon_mismatch(&base_status, Some(&config_b), "0.2.0", Some(&base_exe));
    assert_eq!(
        cfg_mismatch,
        Some(DaemonMismatch::Config {
            daemon_config: Some(config_a),
            requested_config: config_b,
        })
    );
}

#[tokio::test]
async fn run_headless_via_daemon_applies_options_streams_output_and_supports_session_modes() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("headless-mock.sock");
    let note_path = dir.path().join("note.txt");
    std::fs::write(&note_path, "attached context").expect("write attachment");

    let (seen_requests_tx, mut seen_requests_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = spawn_mock_headless_daemon(&sock_path, seen_requests_tx);

    let (out, err, run1_requests) = run_headless_test_case(
        &sock_path,
        &mut seen_requests_rx,
        RunArgs {
            prompt: "summarize".to_owned(),
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    model: Some(TEST_MODEL.to_owned()),
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..ProviderArgs::default()
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: None,
                trust: false,
                mode: Some(PermissionMode::Plan),
            },
            attach: vec![note_path],
            session: RunSessionArgs::default(),
            daemon: DaemonFlags::default(),
            detach: false,
        },
    )
    .await;
    assert_eq!(out, "hello world\n");
    assert!(err.contains("[session] session-new"));
    assert_headless_teardown(&run1_requests, "session-new", false);

    let (out, err, run2_requests) = run_headless_test_case(
        &sock_path,
        &mut seen_requests_rx,
        RunArgs {
            prompt: "follow up".to_owned(),
            workspace: WorkspaceArgs {
                cwd: Some(dir.path().to_path_buf()),
                ..WorkspaceArgs::default()
            },
            attach: Vec::new(),
            session: RunSessionArgs {
                continue_session: true,
                fork: true,
                ..RunSessionArgs::default()
            },
            daemon: DaemonFlags::default(),
            detach: true,
        },
    )
    .await;
    assert_eq!(out, "session-forked\n");
    assert!(err.contains("[session] session-forked (detached)"));
    assert_headless_teardown(&run2_requests, "session-forked", true);

    let (_, err, run3_requests) = run_headless_test_case(
        &sock_path,
        &mut seen_requests_rx,
        RunArgs {
            prompt: "continue".to_owned(),
            workspace: WorkspaceArgs {
                cwd: Some(dir.path().to_path_buf()),
                ..WorkspaceArgs::default()
            },
            attach: Vec::new(),
            session: RunSessionArgs {
                continue_session: true,
                ..RunSessionArgs::default()
            },
            daemon: DaemonFlags::default(),
            detach: false,
        },
    )
    .await;
    assert!(err.contains("[session] resumed session-latest"));
    assert_headless_teardown(&run3_requests, "session-latest", false);

    server.abort();
    let methods: Vec<String> = run1_requests
        .into_iter()
        .chain(run2_requests)
        .chain(run3_requests)
        .map(|(m, _)| m)
        .collect();
    for expected in [
        "initialize",
        "session/new",
        "session/set_config_option",
        "session/set_mode",
        "session/prompt",
        "session/close",
        "daemon/detach",
        "session/list",
        "session/fork",
        "session/resume",
    ] {
        assert!(
            methods.iter().any(|m| m == expected),
            "expected RPC `{expected}` in {methods:?}"
        );
    }
}

#[tokio::test]
async fn run_headless_via_daemon_closes_session_on_prompt_error() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("headless-err-mock.sock");
    let (seen_requests_tx, mut seen_requests_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = spawn_mock_headless_daemon(&sock_path, seen_requests_tx);

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let prompt_err = run_headless_via_daemon(
        RunArgs {
            prompt: "fail-prompt".to_owned(),
            workspace: WorkspaceArgs {
                cwd: Some(dir.path().to_path_buf()),
                ..WorkspaceArgs::default()
            },
            attach: Vec::new(),
            session: RunSessionArgs::default(),
            daemon: DaemonFlags::default(),
            detach: false,
        },
        &sock_path,
        4096,
        &mut stdout,
        &mut stderr,
    )
    .await
    .expect_err("prompt RPC error must fail headless run");
    assert!(prompt_err.to_string().contains("mock prompt failure"));

    server.abort();
    let mut requests = Vec::new();
    while let Ok(req) = seen_requests_rx.try_recv() {
        requests.push(req);
    }
    assert_headless_teardown(&requests, "session-new", false);
}

#[tokio::test]
async fn daemon_stream_output_formats_frames_newlines_and_permission_policy() {
    let (client_stream, server_stream) = UnixStream::pair().expect("unix stream pair");
    let mut client = DaemonClient::from_stream(client_stream);
    let mut server_reader = LineReader::new(server_stream);

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut stream = DaemonStreamOutput::new(&mut stdout, &mut stderr);

    // Chunk without trailing newline, followed by tool_call (which inserts the newline first),
    // failed tool_call_update, another chunk without newline, and explicit finish_line().
    let frames = [
        DaemonFrame::Notification(Notification::new(
            "session/update",
            json!({
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "text": "partial" }
                }
            }),
        )),
        DaemonFrame::Notification(Notification::new(
            "session/update",
            json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "name": "bash"
                }
            }),
        )),
        DaemonFrame::Notification(Notification::new(
            "session/update",
            json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "status": "failed",
                    "title": "bash",
                    "rawOutput": "exit 1"
                }
            }),
        )),
        DaemonFrame::Notification(Notification::new(
            "session/update",
            json!({
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "text": "done" }
                }
            }),
        )),
    ];
    for frame in frames {
        stream
            .handle_frame(&mut client, frame, false)
            .await
            .expect("handle notification frame");
    }

    // Non-observer auto-denies permission requests with `reject_once`.
    let perm_req = Request::new(
        json!(7),
        "session/request_permission",
        json!({ "toolCall": { "title": "write file" } }),
    );
    stream
        .handle_frame(&mut client, DaemonFrame::Request(perm_req.clone()), false)
        .await
        .expect("handle interactive permission");

    // Observer mode ignores permission requests without writing a response or stderr line.
    stream
        .handle_frame(&mut client, DaemonFrame::Request(perm_req), true)
        .await
        .expect("handle observer permission");

    stream.finish_line().expect("finish trailing line");
    // Repeated finish_line() is a no-op once terminated by a newline.
    stream.finish_line().expect("idempotent finish_line");
    drop(client);

    assert_eq!(String::from_utf8(stdout).expect("utf8"), "partial\ndone\n");
    let err_out = String::from_utf8(stderr).expect("utf8");
    assert_eq!(
        err_out,
        indoc! {"
            [tool] bash
            [tool:error] bash: exit 1
            [permission] auto-denying non-interactive prompt: write file
        "}
    );

    let line = server_reader
        .read_line()
        .await
        .expect("read permission response")
        .expect("non-observer response sent");
    let resp: Value = serde_json::from_str(&line).expect("parse response json");
    assert_eq!(resp["id"], json!(7));
    assert_eq!(resp["result"]["outcome"]["optionId"], "reject_once");
    assert!(
        server_reader.read_line().await.expect("read eof").is_none(),
        "observer mode must not emit a second permission response"
    );
}

#[tokio::test]
async fn bridge_stdio_to_unix_exits_when_daemon_closes_while_stdin_stays_open() {
    const PAYLOAD: &str = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;

    let (client_stream, server_stream) = UnixStream::pair().expect("unix stream pair");
    let (_stdin_tx, stdin_rx) = tokio::io::duplex(64);
    let (mut stdout_rx, stdout_tx) = tokio::io::duplex(64);

    let server = tokio::spawn(async move {
        let mut writer = server_stream;
        writer
            .write_all(format!("{PAYLOAD}\n").as_bytes())
            .await
            .expect("write daemon line");
        writer.shutdown().await.expect("shutdown daemon write");
        drop(writer);
    });

    let bridge = bridge_stdio_to_unix(stdin_rx, stdout_tx, client_stream);
    tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge should exit promptly when daemon closes")
        .expect("bridge ok");
    server.await.expect("server join");

    let mut reader = LineReader::new(&mut stdout_rx);
    let line = reader
        .read_line()
        .await
        .expect("read stdout")
        .expect("daemon line forwarded");
    assert_eq!(line, PAYLOAD);
}

fn spawn_mock_stop_daemon(
    sock_path: PathBuf,
    reported_pid: u32,
    keep_alive: bool,
    on_disconnect: Option<tokio::sync::oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    let (listener, guard) = bind_private_unix_listener(&sock_path).expect("bind mock daemon");
    tokio::spawn(async move {
        let _socket_guard = guard;
        if let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            while let Ok(Some(line)) = reader.read_line().await {
                if let Ok(req) = ox_jsonrpc::parse_request(&line)
                    && let Some(id) = req.id
                {
                    let result = if req.method == "daemon/status" {
                        json!({
                            "pid": reported_pid,
                            "version": "0.0.0",
                            "socketPath": sock_path.display().to_string(),
                            "startedAt": "2026-01-01T00:00:00Z",
                            "uptimeSecs": 0,
                            "autoStarted": false,
                            "attachedClients": 1,
                            "liveSessions": 0,
                            "activeStandingHooks": 0,
                        })
                    } else {
                        json!({ "ok": true })
                    };
                    _ = write_message(&mut write_half, &Response::ok(id, result)).await;
                    if req.method == "daemon/shutdown" {
                        break;
                    }
                }
            }
        }
        if keep_alive {
            while listener.accept().await.is_ok() {}
        } else {
            drop(listener);
            if let Some(tx) = on_disconnect {
                _ = tx.send(());
            }
        }
    })
}

async fn mock_daemon_with_sessions(
    sessions: serde_json::Value,
) -> (TempDir, DaemonClient, tokio::task::JoinHandle<()>) {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("attach-mock.sock");
    let (listener, guard) = bind_private_unix_listener(&sock_path).expect("bind mock daemon");
    let server = tokio::spawn(async move {
        let _socket_guard = guard;
        if let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            while let Ok(Some(line)) = reader.read_line().await {
                if let Ok(req) = ox_jsonrpc::parse_request(&line)
                    && let Some(id) = req.id
                {
                    let reply = Response::ok(id, json!({ "sessions": sessions }));
                    _ = write_message(&mut write_half, &reply).await;
                }
            }
        }
    });
    let client = DaemonClient::connect(&sock_path)
        .await
        .expect("connect mock daemon");
    (dir, client, server)
}

fn resolve_target(
    flags: &DaemonFlags,
    detach: bool,
    workspace: &WorkspaceArgs,
    mode: DaemonOverrideMode,
    default_config_path: Option<PathBuf>,
    env_pair: Option<(&str, &str)>,
) -> Result<Option<DaemonClientTarget>> {
    let storage = SessionStorageArgs::default();
    resolve_daemon_client_target_with(
        DaemonClientTargetRequest {
            flags,
            detach,
            workspace,
            storage: &storage,
            config_from_cli: false,
            mode,
        },
        default_config_path,
        |var| env_pair.and_then(|(k, v)| (k == var).then(|| v.to_owned())),
    )
}

#[derive(Clone, Copy)]
enum MockShutdownBehavior {
    AcceptAndStop,
    AcceptButStayAlive,
    RefuseBusy(usize),
}

fn spawn_mock_mismatch_daemon(
    sock_path: &Path,
    status_payload: Value,
    shutdown_behavior: MockShutdownBehavior,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    let (listener, guard) = bind_private_unix_listener(sock_path).expect("bind mock daemon");
    let shutdown_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_flag = std::sync::Arc::clone(&shutdown_called);
    let task = tokio::spawn(async move {
        let _socket_guard = guard;
        while let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            let mut stop_server = false;
            while let Ok(Some(line)) = reader.read_line().await {
                if let Ok(req) = ox_jsonrpc::parse_request(&line)
                    && let Some(id) = req.id
                {
                    let (result, close_conn) = match req.method.as_str() {
                        "daemon/status" => (status_payload.clone(), false),
                        "daemon/shutdown" => {
                            shutdown_flag.store(true, std::sync::atomic::Ordering::Release);
                            match shutdown_behavior {
                                MockShutdownBehavior::AcceptAndStop => {
                                    stop_server = true;
                                    (json!({ "ok": true }), true)
                                }
                                MockShutdownBehavior::AcceptButStayAlive => {
                                    (json!({ "ok": true }), true)
                                }
                                MockShutdownBehavior::RefuseBusy(live) => {
                                    (json!({ "ok": false, "liveSessions": live }), false)
                                }
                            }
                        }
                        "shutdown" => (json!({ "ok": true }), true),
                        _ => (json!({ "ok": true }), false),
                    };
                    _ = write_message(&mut write_half, &Response::ok(id, result)).await;
                    if close_conn {
                        break;
                    }
                }
            }
            if stop_server {
                break;
            }
        }
    });
    (shutdown_called, task)
}

fn spawn_mock_headless_daemon(
    sock_path: &Path,
    seen_requests: tokio::sync::mpsc::UnboundedSender<(String, Option<Value>)>,
) -> tokio::task::JoinHandle<()> {
    let (listener, guard) = bind_private_unix_listener(sock_path).expect("bind mock daemon");
    tokio::spawn(async move {
        let _socket_guard = guard;
        while let Ok((stream, _)) = listener.accept().await {
            let tx = seen_requests.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = LineReader::new(read_half);
                while let Ok(Some(line)) = reader.read_line().await {
                    let Ok(req) = ox_jsonrpc::parse_request(&line) else {
                        continue;
                    };
                    _ = tx.send((req.method.clone(), req.params.clone()));
                    let Some(id) = req.id else {
                        continue;
                    };
                    if req.method == "session/prompt" {
                        let fail_prompt = req
                            .params
                            .as_ref()
                            .and_then(|p| p.get("prompt"))
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(|b| b.get("text"))
                            .and_then(Value::as_str)
                            == Some("fail-prompt");
                        if fail_prompt {
                            let err = RpcError::internal_error("mock prompt failure");
                            _ = write_message(&mut write_half, &Response::err(id, err)).await;
                            continue;
                        }
                        let chunk = Notification::new(
                            "session/update",
                            json!({
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "text": "hello world" }
                                }
                            }),
                        );
                        _ = write_message(&mut write_half, &chunk).await;
                    }
                    let result = match req.method.as_str() {
                        "session/new" => json!({ "sessionId": "session-new" }),
                        "session/list" => {
                            json!({ "sessions": [{ "sessionId": "session-latest" }] })
                        }
                        "session/fork" => json!({
                            "sessionId": "session-forked",
                            "modes": {},
                            "configOptions": [],
                        }),
                        "session/close" => json!({ "closed": true }),
                        _ => json!({}),
                    };
                    _ = write_message(&mut write_half, &Response::ok(id, result)).await;
                }
            });
        }
    })
}

async fn run_headless_test_case(
    sock_path: &Path,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, Option<Value>)>,
    args: RunArgs,
) -> (String, String, Vec<(String, Option<Value>)>) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_headless_via_daemon(args, sock_path, 4096, &mut stdout, &mut stderr)
        .await
        .expect("headless daemon run succeeds");
    let mut requests = Vec::new();
    while let Ok(req) = rx.try_recv() {
        requests.push(req);
    }
    (
        String::from_utf8(stdout).expect("utf8 stdout"),
        String::from_utf8(stderr).expect("utf8 stderr"),
        requests,
    )
}

fn assert_headless_teardown(
    requests: &[(String, Option<Value>)],
    expected_session_id: &str,
    expect_detach: bool,
) {
    let has_detach = requests.iter().any(|(m, p)| {
        m == "daemon/detach"
            && p.as_ref()
                .and_then(|v| v.get("sessionId"))
                .and_then(Value::as_str)
                == Some(expected_session_id)
    });
    let has_close_if_last = requests.iter().any(|(m, p)| {
        m == "session/close"
            && p.as_ref()
                .and_then(|v| v.get("sessionId"))
                .and_then(Value::as_str)
                == Some(expected_session_id)
            && p.as_ref()
                .and_then(|v| v.get("ifLastClient"))
                .and_then(Value::as_bool)
                == Some(true)
    });
    if expect_detach {
        assert!(
            has_detach,
            "--detach run must call daemon/detach for {expected_session_id}: {requests:?}"
        );
        assert!(
            !requests.iter().any(|(m, _)| m == "session/close"),
            "--detach run must not close the session: {requests:?}"
        );
    } else {
        assert!(
            has_close_if_last,
            "non-detached run must close {expected_session_id} with ifLastClient=true: {requests:?}"
        );
        assert!(
            !has_detach,
            "non-detached run must not detach: {requests:?}"
        );
    }
}
