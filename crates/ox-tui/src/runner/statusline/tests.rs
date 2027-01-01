use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::Duration;

use ox_jsonrpc::unix::connect_verified;
use ox_jsonrpc::{Response, read_line, write_message};
use ox_protocol::plugin::SessionMode;
use ox_protocol::tui::TranscriptViewMode;
use ratatui::layout::Rect;
use ratatui::text::Line;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};

use super::{
    PluginTransport, PluginWorkerRequest, StatuslineRefresher, connect_transport_with,
    is_width_only_change, render_with_reconnect_using, resolve_socket_path_from,
    spawn_stdio_transport, unix_transport,
};
use crate::render::hit_map::{HitTarget, StatuslineSlashCommand};
use crate::render::statusline::{RenderedStatusline, StatusLineConfig, StatuslineHitRegion};
use crate::test_support::{line_text, test_app};

#[test]
fn resolve_socket_path_prefers_env_then_xdg_then_tmpdir() {
    let explicit = resolve_socket_path_from(
        Some(PathBuf::from("/custom/ox.sock")),
        Some(OsStr::new("/run/user/1000")),
        Some(PathBuf::from("/var/tmp")),
        "1000",
    );
    assert_eq!(explicit, PathBuf::from("/custom/ox.sock"));

    let xdg = resolve_socket_path_from(
        None,
        Some(OsStr::new("/run/user/1000")),
        Some(PathBuf::from("/var/tmp")),
        "1000",
    );
    assert_eq!(xdg, PathBuf::from("/run/user/1000/ox/statusline.sock"));

    let tmp = resolve_socket_path_from(
        Some(PathBuf::new()),
        None,
        Some(PathBuf::from("/var/tmp")),
        "501",
    );
    assert_eq!(tmp, PathBuf::from("/var/tmp/ox-501/statusline.sock"));

    let fallback = resolve_socket_path_from(None, None, None, "501");
    assert_eq!(fallback, PathBuf::from("/tmp/ox-501/statusline.sock"));
}

#[test]
fn width_only_change_detects_pure_resize() {
    let mut app = test_app();
    let a = app.statusline_input(80);
    let b = app.statusline_input(100);
    assert!(is_width_only_change(&a, &b));
    assert!(!is_width_only_change(&a, &a));

    app.set_expanded(true);
    let c = app.statusline_input(100);
    assert!(!is_width_only_change(&a, &c));

    app.set_transcript_view(TranscriptViewMode::Focus);
    let focus_input = app.statusline_input(100);
    assert!(!focus_input.expanded);
    assert!(!is_width_only_change(&a, &focus_input));

    let mut cost_changed = b.clone();
    cost_changed.cost_usd = Some(0.01);
    assert!(!is_width_only_change(&a, &cost_changed));

    let mut today_cost_changed = b.clone();
    today_cost_changed.today_cost_usd = Some(3.25);
    assert!(!is_width_only_change(&a, &today_cost_changed));

    let mut tps_changed = b.clone();
    tps_changed.output_tokens_per_sec = Some(42.0);
    assert!(!is_width_only_change(&a, &tps_changed));

    let mut tasks_changed = b.clone();
    tasks_changed.active_tasks = Some(2);
    assert!(!is_width_only_change(&a, &tasks_changed));

    let mut effort_changed = b.clone();
    effort_changed.reasoning_effort = Some("high".into());
    assert!(!is_width_only_change(&a, &effort_changed));

    let mut mode_changed = b;
    mode_changed.session_mode = Some(SessionMode::Yolo);
    assert!(!is_width_only_change(&a, &mode_changed));
}

#[tokio::test]
async fn refresher_skips_when_disabled_and_debounces_width_only_changes() {
    let disabled = test_app().with_statusline(StatusLineConfig::disabled());
    let mut refresher = StatuslineRefresher::new();
    refresher.poll_refresh(&disabled, 80);
    assert!(!refresher.in_flight);
    assert!(refresher.debounce_deadline().is_none());

    let cmd = vec!["printf".into(), "ok".into()];
    let mut app = test_app().with_statusline(StatusLineConfig::with_command(cmd));
    refresher.poll_refresh(&app, 80);
    assert!(refresher.in_flight);
    assert!(refresher.debounce_deadline().is_none());

    refresher.poll_refresh(&app, 80);
    assert!(refresher.pending_input.is_none());

    refresher.poll_refresh(&app, 100);
    assert!(refresher.debounce_deadline().is_some());
    refresher.poll_refresh(&app, 100);
    assert!(refresher.debounce_deadline().is_some());

    refresher.flush_resize_debounce();
    assert!(refresher.debounce_deadline().is_none());
    assert!(refresher.pending_input.is_some());

    refresher.poll_refresh(&app, 100);
    assert!(refresher.pending_input.is_some());

    let first = refresher.result_rx.recv().await.expect("first result");
    assert_eq!(first.lines().len(), 1);
    assert_eq!(first.regions(), []);
    refresher.complete_in_flight();
    assert!(refresher.in_flight);
    let second = refresher.result_rx.recv().await.expect("second result");
    assert_eq!(second.lines().len(), 1);
    assert_eq!(second.regions(), []);
    refresher.complete_in_flight();
    assert!(!refresher.in_flight);

    refresher.flush_resize_debounce();
    assert!(!refresher.in_flight);

    app.set_expanded(true);
    refresher.poll_refresh(&app, 120);
    assert!(refresher.in_flight);
    _ = refresher.result_rx.recv().await;
    refresher.complete_in_flight();

    refresher.poll_refresh(&app, 140);
    assert!(refresher.debounce_deadline().is_some());
    refresher.flush_resize_debounce();
    assert!(refresher.in_flight);
    _ = refresher.result_rx.recv().await;
    refresher.complete_in_flight();

    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    refresher.worker_tx = Some(closed_tx);
    refresher.spawn_worker = spawn_stub_worker;
    let default_app = test_app().with_statusline(StatusLineConfig::default());
    refresher.poll_refresh(&default_app, 80);
    assert!(refresher.in_flight);
    let respawned = refresher.result_rx.recv().await.expect("stub worker reply");
    assert_eq!(respawned.lines().len(), 1);
    assert_eq!(line_text(&respawned.lines()[0]), "from-stub-worker");
    refresher.complete_in_flight();
}

fn spawn_stub_worker() -> mpsc::UnboundedSender<PluginWorkerRequest> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PluginWorkerRequest>();
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            _ = req
                .reply_tx
                .send(RenderedStatusline::from_lines(vec![Line::from(
                    "from-stub-worker",
                )]));
        }
    });
    tx
}

#[tokio::test]
async fn unix_socket_transport_renders_reconnects_once_and_recovers_from_timeout() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("statusline.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
    let (release_stalled_tx, release_stalled_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream1, _) = listener.accept().await.expect("accept client 1");
        let (r1, mut w1) = stream1.into_split();
        let mut r1 = BufReader::new(r1);
        let req1 = read_line(&mut r1).await.expect("read req 1").expect("eof");
        assert!(req1.contains(r#""render""#));
        write_message(
            &mut w1,
            &Response::ok(
                1,
                json!({ "lines": [concat!("\x1b[32m", "from-socket\x1b[0m")] }),
            ),
        )
        .await
        .expect("write resp 1");
        drop((r1, w1));

        let (stream2, _) = listener.accept().await.expect("accept client 2");
        let (r2, mut w2) = stream2.into_split();
        let mut r2 = BufReader::new(r2);
        let req2_line = read_line(&mut r2).await.expect("read req 2").expect("eof");
        let req2: ox_jsonrpc::Request = serde_json::from_str(&req2_line).expect("parse req 2");
        write_message(
            &mut w2,
            &Response::ok(
                req2.id.expect("req 2 id"),
                json!({ "lines": ["reconnected"] }),
            ),
        )
        .await
        .expect("write resp 2");
        drop((r2, w2));

        let (_stalled1, _) = listener.accept().await.expect("accept stalled 1");
        let (_stalled2, _) = listener.accept().await.expect("accept stalled 2");
        _ = release_stalled_rx.await;
    });

    let app = test_app();
    let input = app.statusline_input(80);
    let mut transport: Option<PluginTransport> = None;
    let mut next_id = 1_u64;
    let mut binary_missing = false;

    let sock_for_connect = sock_path.clone();
    let connect = || {
        let path = sock_for_connect.clone();
        async move {
            (
                tokio::net::UnixStream::connect(&path)
                    .await
                    .ok()
                    .map(unix_transport),
                false,
            )
        }
    };

    let first = render_with_reconnect_using(
        &mut transport,
        &mut next_id,
        &mut binary_missing,
        &input,
        Duration::from_secs(2),
        connect,
    )
    .await;
    assert_eq!(first.lines().len(), 1);
    assert_eq!(line_text(&first.lines()[0]), "from-socket");

    let second = render_with_reconnect_using(
        &mut transport,
        &mut next_id,
        &mut binary_missing,
        &input,
        Duration::from_secs(2),
        connect,
    )
    .await;
    assert_eq!(second.lines().len(), 1);
    assert_eq!(line_text(&second.lines()[0]), "reconnected");

    transport = None;
    let timed_out = render_with_reconnect_using(
        &mut transport,
        &mut next_id,
        &mut binary_missing,
        &input,
        Duration::from_millis(50),
        connect,
    )
    .await;
    assert_eq!(timed_out.lines(), []);
    assert_eq!(timed_out.regions(), []);
    assert!(transport.is_none());

    _ = release_stalled_tx.send(());
    server.await.expect("server task finished");
}

#[tokio::test]
async fn connect_transport_with_handles_daemon_spawn_stdio_fallback_and_missing_binary() {
    let dir = TempDir::new().expect("tempdir");
    let app = test_app();
    let input = app.statusline_input(80);

    let live_sock = dir.path().join("live.sock");
    let live_listener = UnixListener::bind(&live_sock).expect("bind live socket");
    let live_server = tokio::spawn(async move {
        let (stream, _) = live_listener.accept().await.expect("accept live client");
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        let line = read_line(&mut r).await.expect("read req").expect("eof");
        let req: ox_jsonrpc::Request = serde_json::from_str(&line).expect("parse req");
        write_message(
            &mut w,
            &Response::ok(req.id.expect("req id"), json!({ "lines": ["from-live"] })),
        )
        .await
        .expect("write resp");
    });
    let mut live_missing = false;
    let mut live_transport =
        connect_transport_with(&live_sock, connect_verified, || None, &mut live_missing)
            .await
            .expect("live verified socket connects");
    assert!(!live_missing);
    let live_output = live_transport.render(1, &input).await.expect("live render");
    assert_eq!(live_output.lines, vec!["from-live"]);
    live_server.await.expect("live server finished");

    let mut missing = false;
    let absent_sock = dir.path().join("absent.sock");
    let none = connect_transport_with(&absent_sock, connect_verified, || None, &mut missing).await;
    assert!(none.is_none());
    assert!(missing);

    let stdio_script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_statusline.sh");

    let mut missing_flag = false;
    let mut fallback = connect_transport_with(
        &absent_sock,
        connect_verified,
        || Some(stdio_script.clone()),
        &mut missing_flag,
    )
    .await
    .expect("fallback stdio transport");
    assert!(!missing_flag);
    let output = fallback.render(41, &input).await.expect("stdio render");
    assert_eq!(output.lines, vec!["from-stdio"]);

    let non_socket = dir.path().join("not-a-socket");
    fs::write(&non_socket, "plain").expect("write non-socket file");
    let mut non_sock_missing = false;
    let direct_fallback = connect_transport_with(
        &non_socket,
        connect_verified,
        || Some(stdio_script.clone()),
        &mut non_sock_missing,
    )
    .await;
    assert!(direct_fallback.is_some());
    assert!(!non_sock_missing);

    let mut non_sock_absent = false;
    let none_non_sock =
        connect_transport_with(&non_socket, connect_verified, || None, &mut non_sock_absent).await;
    assert!(none_non_sock.is_none());
    assert!(non_sock_absent);

    let direct_stdio = spawn_stdio_transport(&stdio_script);
    assert!(direct_stdio.is_some());
}

#[tokio::test]
async fn connect_transport_with_falls_back_to_stdio_on_permission_denied() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("untrusted.sock");
    let stdio_script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_statusline.sh");
    let app = test_app();
    let input = app.statusline_input(80);

    // Initial PermissionDenied skips daemon spawn and falls back directly to stdio.
    let mut initial_attempts = 0usize;
    let mut initial_missing = false;
    let mut initial_fallback = connect_transport_with(
        &sock_path,
        async |_| {
            initial_attempts += 1;
            Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "peer UID mismatch",
            ))
        },
        || Some(stdio_script.clone()),
        &mut initial_missing,
    )
    .await
    .expect("initial PermissionDenied should fall back to stdio");
    assert_eq!(initial_attempts, 1);
    assert!(!initial_missing);
    let initial_output = initial_fallback
        .render(1, &input)
        .await
        .expect("initial fallback stdio render");
    assert_eq!(initial_output.lines, vec!["from-stdio"]);

    // Post-spawn PermissionDenied breaks out of the retry loop on the first retry.
    let mut retry_attempts = 0usize;
    let mut retry_missing = false;
    let mut retry_fallback = connect_transport_with(
        &sock_path,
        async |_| {
            retry_attempts += 1;
            if retry_attempts == 1 {
                Err(io::Error::new(ErrorKind::NotFound, "socket missing"))
            } else {
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "peer UID mismatch",
                ))
            }
        },
        || Some(stdio_script.clone()),
        &mut retry_missing,
    )
    .await
    .expect("post-spawn PermissionDenied should fall back to stdio");
    assert_eq!(retry_attempts, 2);
    assert!(!retry_missing);
    let retry_output = retry_fallback
        .render(2, &input)
        .await
        .expect("retry fallback stdio render");
    assert_eq!(retry_output.lines, vec!["from-stdio"]);
}

#[tokio::test(start_paused = true)]
async fn hung_custom_statusline_command_times_out_and_clears_in_flight() {
    let cmd = vec!["sleep".into(), "60".into()];
    let app = test_app().with_statusline(StatusLineConfig::with_command(cmd));
    let mut refresher = StatuslineRefresher::new();

    refresher.poll_refresh(&app, 80);
    assert!(refresher.in_flight);

    let rendered = refresher
        .result_rx
        .recv()
        .await
        .expect("hung statusline command must resolve on timeout");
    assert_eq!(rendered.lines(), []);

    refresher.complete_in_flight();
    assert!(!refresher.in_flight);
}

#[tokio::test]
async fn command_change_refreshes_immediately_and_bypasses_resize_debounce() {
    let mut app = test_app().with_statusline(StatusLineConfig::with_command(vec![
        "printf".into(),
        "cmd-a".into(),
    ]));
    let mut refresher = StatuslineRefresher::new();

    refresher.poll_refresh(&app, 80);
    assert!(refresher.in_flight);
    let rendered_a = refresher.result_rx.recv().await.expect("cmd-a output");
    assert_eq!(rendered_a.lines().len(), 1);
    assert_eq!(line_text(&rendered_a.lines()[0]), "cmd-a");
    refresher.complete_in_flight();

    // Identical input + identical command is deduplicated.
    refresher.poll_refresh(&app, 80);
    assert!(!refresher.in_flight);

    // Changing command with identical StatusLineInput dispatches immediately.
    app = app.with_statusline(StatusLineConfig::with_command(vec![
        "printf".into(),
        "cmd-b".into(),
    ]));
    refresher.poll_refresh(&app, 80);
    assert!(refresher.in_flight);
    assert!(refresher.debounce_deadline().is_none());
    let rendered_b = refresher.result_rx.recv().await.expect("cmd-b output");
    assert_eq!(rendered_b.lines().len(), 1);
    assert_eq!(line_text(&rendered_b.lines()[0]), "cmd-b");
    refresher.complete_in_flight();

    // Changing command AND width simultaneously must dispatch immediately, not debounce.
    app = app.with_statusline(StatusLineConfig::with_command(vec![
        "printf".into(),
        "cmd-c".into(),
    ]));
    refresher.poll_refresh(&app, 100);
    assert!(refresher.in_flight);
    assert!(refresher.debounce_deadline().is_none());
    let rendered_c = refresher.result_rx.recv().await.expect("cmd-c output");
    assert_eq!(rendered_c.lines().len(), 1);
    assert_eq!(line_text(&rendered_c.lines()[0]), "cmd-c");
    refresher.complete_in_flight();

    // Clearing custom command back to None with identical input dispatches to the plugin worker.
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    refresher.worker_tx = Some(worker_tx);
    app = app.with_statusline(StatusLineConfig::default());
    refresher.poll_refresh(&app, 100);
    assert!(refresher.in_flight);
    assert!(refresher.debounce_deadline().is_none());
    let req = worker_rx
        .try_recv()
        .expect("clearing command must dispatch to plugin worker");
    assert_eq!(req.input.width, 100);
}

#[tokio::test]
async fn rpc_render_filters_regions_skips_unknown_actions_and_clears_on_empty_lines() {
    let payloads = vec![
        json!({
            "lines": ["model  21%"],
            "regions": [
                {
                    "row": 0,
                    "col": 0,
                    "width": 5,
                    "action": { "type": "slash_command", "command": "/quit" }
                },
                {
                    "row": 0,
                    "col": 7,
                    "width": 3,
                    "action": { "type": "slash_command", "command": "/context" }
                }
            ]
        }),
        json!({
            "lines": ["model  42%"],
            "regions": [
                {
                    "row": 0,
                    "col": 0,
                    "width": 5,
                    "action": { "type": "open_url", "url": "https://example.com" }
                },
                {
                    "row": 0,
                    "col": 7,
                    "width": 3,
                    "action": { "type": "slash_command", "command": "/context" }
                }
            ]
        }),
        json!({
            "lines": [""],
            "regions": [
                {
                    "row": 0,
                    "col": 0,
                    "width": 3,
                    "action": { "type": "slash_command", "command": "/context" }
                }
            ]
        }),
    ];

    let results = render_rpc_payloads(payloads).await;
    let [mixed, forward_compat, empty] = results.as_slice() else {
        panic!("expected 3 rendered results, got {}", results.len());
    };
    let expected_context = [StatuslineHitRegion {
        local_area: Rect::new(7, 0, 3, 1),
        target: HitTarget::StatuslineCommand(StatuslineSlashCommand::Context),
    }];

    assert_eq!(mixed.lines().len(), 1);
    assert_eq!(line_text(&mixed.lines()[0]), "model  21%");
    assert_eq!(mixed.regions(), expected_context);

    assert_eq!(forward_compat.lines().len(), 1);
    assert_eq!(line_text(&forward_compat.lines()[0]), "model  42%");
    assert_eq!(forward_compat.regions(), expected_context);

    assert_eq!(empty.lines(), []);
    assert_eq!(empty.regions(), []);
}

async fn render_rpc_payloads(payloads: Vec<serde_json::Value>) -> Vec<RenderedStatusline> {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("statusline-regions.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
    let count = payloads.len();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept client");
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        for payload in payloads {
            let line = read_line(&mut reader)
                .await
                .expect("read request")
                .expect("request line");
            let req: ox_jsonrpc::Request = serde_json::from_str(&line).expect("parse request");
            write_message(
                &mut write_half,
                &Response::ok(req.id.expect("request id"), payload),
            )
            .await
            .expect("write response");
        }
    });

    let app = test_app();
    let input = app.statusline_input(80);
    let mut transport: Option<PluginTransport> = None;
    let mut next_id = 1_u64;
    let mut binary_missing = false;
    let sock_for_connect = sock_path.clone();
    let connect = || {
        let path = sock_for_connect.clone();
        async move {
            (
                tokio::net::UnixStream::connect(&path)
                    .await
                    .ok()
                    .map(unix_transport),
                false,
            )
        }
    };

    let mut results = Vec::with_capacity(count);
    for _ in 0..count {
        results.push(
            render_with_reconnect_using(
                &mut transport,
                &mut next_id,
                &mut binary_missing,
                &input,
                Duration::from_secs(2),
                connect,
            )
            .await,
        );
    }

    server.await.expect("server task finished");
    results
}
