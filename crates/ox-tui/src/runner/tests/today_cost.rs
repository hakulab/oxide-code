use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ox_core::plugin::{
    METHOD_STATS_TODAY, NoopHostCallback, PluginCapabilities, PluginClient, PluginError,
    PluginLifecycleEvent, PluginManifest, RPC_METHOD_NOT_FOUND, StatsTodayResult,
};
use ox_jsonrpc::{Response, RpcError, serve_ndjson};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::io::duplex;
use tokio::sync::Notify;

use super::super::events::{
    handle_background_event, handle_plugin_lifecycle_today_cost, handle_today_cost_rollover,
    prepare_loop_iteration, request_today_cost_refresh, today_rollover_deadline,
};
use super::super::state::{BackgroundEvent, LoopState, TodayCostError, TodayCostOutcome};
use super::TestHost;
use crate::render::statusline::StatusLineConfig;
use crate::test_support::test_app;

fn today_statusline_config() -> StatusLineConfig {
    toml::from_str("[cost]\nmode = \"session_and_today\"\n").expect("parse today statusline config")
}

async fn mock_stats_today_plugin(
    name: &str,
    calls: Arc<AtomicUsize>,
    gate: Option<Arc<Notify>>,
    responses: Vec<Result<StatsTodayResult, RpcError>>,
) -> Arc<PluginClient> {
    let (client_read, server_write) = duplex(8192);
    let (server_read, client_write) = duplex(8192);
    let plugin_name = name.to_owned();
    let responses = Arc::new(std::sync::Mutex::new(
        responses
            .into_iter()
            .collect::<std::collections::VecDeque<_>>(),
    ));

    tokio::spawn(async move {
        _ = serve_ndjson(
            server_read,
            server_write,
            async move |_lines, _writer, req| {
                let id = req.id.expect("request id");
                match req.method.as_str() {
                    "initialize" => {
                        let manifest = PluginManifest {
                            capabilities: PluginCapabilities {
                                stats_today: true,
                                ..PluginCapabilities::default()
                            },
                            ..PluginManifest::new(plugin_name.clone(), "0.1.0")
                        };
                        ox_jsonrpc::DispatchAction::Reply(Response::ok_serialize(id, &manifest))
                    }
                    METHOD_STATS_TODAY => {
                        calls.fetch_add(1, Ordering::SeqCst);
                        if let Some(gate) = &gate {
                            gate.notified().await;
                        }
                        let next = responses
                            .lock()
                            .expect("lock responses")
                            .pop_front()
                            .unwrap_or_else(|| {
                                Ok(StatsTodayResult {
                                    date: "2026-04-12".to_owned(),
                                    cost_usd: Some(0.0),
                                    resets_at_ms: None,
                                })
                            });
                        match next {
                            Ok(res) => {
                                ox_jsonrpc::DispatchAction::Reply(Response::ok_serialize(id, &res))
                            }
                            Err(err) => ox_jsonrpc::DispatchAction::Reply(Response::err(id, err)),
                        }
                    }
                    "shutdown" => ox_jsonrpc::DispatchAction::Shutdown(Response::ok(id, json!({}))),
                    other => ox_jsonrpc::DispatchAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        )
        .await;
    });

    Arc::new(
        PluginClient::from_io(
            client_read,
            client_write,
            json!({}),
            Duration::from_secs(5),
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("initialize mock stats plugin"),
    )
}

#[tokio::test]
async fn today_cost_skips_when_mode_is_session_and_fetches_when_enabled() {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = mock_stats_today_plugin(
        "ox-plugin-stats",
        Arc::clone(&calls),
        None,
        vec![Ok(StatsTodayResult {
            date: "2026-04-12".to_owned(),
            cost_usd: Some(3.75),
            resets_at_ms: Some(2_000_000),
        })],
    )
    .await;

    // Default session-only config does not query stats/today.
    let mut session_app = test_app().with_plugins(vec![Arc::clone(&plugin)]);
    let host: TestHost<'_, TestBackend> = TestHost::default();
    let session_state = LoopState::new((80, 24), &mut session_app, &host);
    assert!(!session_state.today_cost.in_flight);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Enabling session_and_today triggers startup fetch and populates StatusLineInput.
    let mut app = test_app()
        .with_statusline(today_statusline_config())
        .with_plugins(vec![plugin]);
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);
    assert!(state.today_cost.in_flight);

    let event = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("today cost response before timeout")
        .expect("background event");
    handle_background_event(event, &mut app, &mut state, &mut host);

    assert!(!state.today_cost.in_flight);
    assert_eq!(app.today_cost_usd(), Some(3.75));
    assert_eq!(app.statusline_input(80).today_cost_usd, Some(3.75));
    assert_eq!(state.today_cost.resets_at_ms, Some(2_000_000));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn today_cost_single_flight_coalesces_refreshes_and_handles_errors() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let plugin = mock_stats_today_plugin(
        "ox-plugin-stats",
        Arc::clone(&calls),
        Some(Arc::clone(&gate)),
        vec![
            Ok(StatsTodayResult {
                date: "2026-04-12".to_owned(),
                cost_usd: Some(1.5),
                resets_at_ms: Some(5_000_000),
            }),
            Ok(StatsTodayResult {
                date: "2026-04-12".to_owned(),
                cost_usd: Some(2.25),
                resets_at_ms: Some(5_000_000),
            }),
        ],
    )
    .await;

    let mut app = test_app()
        .with_statusline(today_statusline_config())
        .with_plugins(vec![plugin]);
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);
    assert!(state.today_cost.in_flight);

    // Queue multiple concurrent refresh requests while the first RPC is in flight.
    request_today_cost_refresh(&mut app, &mut state);
    request_today_cost_refresh(&mut app, &mut state);
    assert!(state.today_cost.pending_refresh);

    gate.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("first response")
        .expect("background event");
    handle_background_event(first, &mut app, &mut state, &mut host);
    assert_eq!(app.today_cost_usd(), Some(1.5));
    assert!(state.today_cost.in_flight, "follow-up refresh must launch");
    assert!(!state.today_cost.pending_refresh);

    gate.notify_one();
    let second = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("second response")
        .expect("background event");
    handle_background_event(second, &mut app, &mut state, &mut host);
    assert_eq!(app.today_cost_usd(), Some(2.25));
    assert!(!state.today_cost.in_flight);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Transient timeout retains previous spend.
    let generation = state.today_cost.generation;
    handle_background_event(
        BackgroundEvent::TodayCost(TodayCostOutcome {
            generation,
            result: Err(TodayCostError::Timeout),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), Some(2.25));

    // RPC_METHOD_NOT_FOUND clears cached spend and rollover deadline.
    handle_background_event(
        BackgroundEvent::TodayCost(TodayCostOutcome {
            generation,
            result: Err(TodayCostError::Rpc(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                message: "method not found".to_owned(),
            })),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);
}

#[tokio::test]
async fn today_cost_rollover_and_lifecycle_unavailable_clear_without_tight_loop() {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = mock_stats_today_plugin(
        "ox-plugin-stats",
        Arc::clone(&calls),
        None,
        vec![
            Ok(StatsTodayResult {
                date: "2026-04-12".to_owned(),
                cost_usd: Some(4.0),
                resets_at_ms: Some(1_000_000),
            }),
            Ok(StatsTodayResult {
                date: "2026-04-13".to_owned(),
                cost_usd: Some(0.0),
                resets_at_ms: Some(90_000_000),
            }),
        ],
    )
    .await;

    let mut app = test_app()
        .with_statusline(today_statusline_config())
        .with_plugins(vec![plugin]);
    app.set_wall_clock_ms_override(Some(999_000));
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);

    let initial = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("initial response")
        .expect("event");
    handle_background_event(initial, &mut app, &mut state, &mut host);
    assert_eq!(app.today_cost_usd(), Some(4.0));
    assert!(today_rollover_deadline(&app, &state.today_cost).is_some());

    // Advance wall clock past resets_at_ms: prepare_loop_iteration clears resets_at_ms and refreshes.
    app.set_wall_clock_ms_override(Some(1_000_000));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
    _ = prepare_loop_iteration(&mut terminal, &mut app, &mut state, &mut host)
        .await
        .expect("prepare loop iteration");
    assert_eq!(state.today_cost.resets_at_ms, None);
    assert!(state.today_cost.in_flight);

    let rolled = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("rollover response")
        .expect("event");
    handle_background_event(rolled, &mut app, &mut state, &mut host);
    assert_eq!(app.today_cost_usd(), Some(0.0));
    assert_eq!(state.today_cost.resets_at_ms, Some(90_000_000));

    // Lifecycle Unavailable clears cached spend when no healthy stats_today plugin remains.
    app.set_today_cost_usd(Some(5.0));
    let unavailable = PluginLifecycleEvent::Unavailable {
        plugin: "ox-plugin-stats".to_owned(),
        reason: "crashed".to_owned(),
    };
    app.apply_plugin_lifecycle_event(unavailable.clone());
    handle_plugin_lifecycle_today_cost(&unavailable, &mut app, &mut state);
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);

    // Calling rollover with no healthy plugin stays cleared and does not loop.
    handle_today_cost_rollover(&mut app, &mut state);
    assert!(!state.today_cost.in_flight);
    assert_eq!(state.today_cost.resets_at_ms, None);
}
