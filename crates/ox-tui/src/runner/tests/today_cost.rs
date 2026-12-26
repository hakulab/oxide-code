use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::plugin::{
    METHOD_STATS_TODAY, NoopHostCallback, PluginCapabilities, PluginClient, PluginError,
    PluginLifecycleEvent, PluginManifest, RPC_METHOD_NOT_FOUND, StatsTodayResult,
};
use ox_core::subagent::{TeamEvent, TeammateState};
use ox_jsonrpc::{Response, RpcError, serve_ndjson};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::io::duplex;
use tokio::sync::Notify;

use super::super::events::{
    handle_background_event, handle_team_select, handle_today_cost_rollover,
    is_today_cost_agent_trigger, prepare_loop_iteration, request_today_cost_refresh,
    today_rollover_deadline,
};
use super::super::state::{ActiveTurn, BackgroundEvent, LoopState, TodayCostOutcome};
use super::super::{handle_plugin_lifecycle_select, handle_side_select};
use super::TestHost;
use crate::render::statusline::StatusLineConfig;
use crate::test_support::test_app;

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
    app.set_wall_clock_ms_override(Some(1_000_000));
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
    app.set_wall_clock_ms_override(Some(1_000_000));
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
            result: Err(PluginError::Timeout(2_000)),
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
            result: Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                message: "method not found".to_owned(),
            }),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);
}

#[tokio::test]
async fn today_cost_discards_stale_generation_after_mid_flight_unavailable() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let plugin = mock_stats_today_plugin(
        "ox-plugin-stats",
        Arc::clone(&calls),
        Some(Arc::clone(&gate)),
        vec![Ok(StatsTodayResult {
            date: "2026-04-12".to_owned(),
            cost_usd: Some(8.5),
            resets_at_ms: Some(9_000_000),
        })],
    )
    .await;

    let mut app = test_app()
        .with_statusline(today_statusline_config())
        .with_plugins(vec![plugin]);
    app.set_wall_clock_ms_override(Some(1_000_000));
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);
    assert!(state.today_cost.in_flight);

    // Plugin becomes unavailable mid-flight, bumping generation and clearing state.
    handle_plugin_lifecycle_select(
        Some(PluginLifecycleEvent::Unavailable {
            plugin: "ox-plugin-stats".to_owned(),
            reason: "crashed".to_owned(),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);

    // Release the in-flight RPC. The stale response must be ignored while clearing in_flight.
    gate.notify_one();
    let expired_event = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("stale response")
        .expect("event");
    handle_background_event(expired_event, &mut app, &mut state, &mut host);
    assert!(!state.today_cost.in_flight);
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);
}

#[tokio::test]
async fn today_cost_rollover_and_resets_at_bounds_prevent_tight_loops() {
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

    // Advance wall clock past resets_at_ms: prepare_loop_iteration clears resets_at_ms and
    // triggers one rollover refresh.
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

    // Plugin returning resets_at_ms ≤ now must not arm a rollover timer.
    let generation = state.today_cost.generation;
    handle_background_event(
        BackgroundEvent::TodayCost(TodayCostOutcome {
            generation,
            result: Ok(StatsTodayResult {
                date: "2026-04-13".to_owned(),
                cost_usd: Some(0.5),
                resets_at_ms: Some(1_000_000),
            }),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), Some(0.5));
    assert_eq!(state.today_cost.resets_at_ms, None);
    assert!(today_rollover_deadline(&app, &state.today_cost).is_none());

    // Extreme future resets_at_ms (i64::MAX) must not panic in Instant arithmetic.
    state.today_cost.resets_at_ms = Some(i64::MAX);
    _ = today_rollover_deadline(&app, &state.today_cost);

    // Lifecycle Unavailable for an unrelated plugin keeps cached spend intact.
    handle_plugin_lifecycle_select(
        Some(PluginLifecycleEvent::Unavailable {
            plugin: "unrelated-plugin".to_owned(),
            reason: "crashed".to_owned(),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), Some(0.5));

    // Lifecycle Unavailable for the sole stats_today plugin clears spend without looping.
    handle_plugin_lifecycle_select(
        Some(PluginLifecycleEvent::Unavailable {
            plugin: "ox-plugin-stats".to_owned(),
            reason: "crashed".to_owned(),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert_eq!(app.today_cost_usd(), None);
    assert_eq!(state.today_cost.resets_at_ms, None);

    handle_today_cost_rollover(&mut app, &mut state);
    assert!(!state.today_cost.in_flight);
    assert_eq!(state.today_cost.resets_at_ms, None);
}

#[test]
fn today_cost_agent_event_trigger_rules() {
    let mut active_turn = ActiveTurn::default();
    assert!(is_today_cost_agent_trigger(
        Some(&AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            messages: Vec::new(),
        }),
        &active_turn
    ));
    assert!(is_today_cost_agent_trigger(
        Some(&AgentEvent::Error("boom".to_owned())),
        &active_turn
    ));
    assert!(is_today_cost_agent_trigger(
        Some(&AgentEvent::ToolCallStart {
            id: "t1".to_owned(),
            name: "read".to_owned(),
            arguments: json!({}),
            summary: None,
        }),
        &active_turn
    ));
    _ = active_turn.active_tool_calls.insert("t1".to_owned());
    assert!(!is_today_cost_agent_trigger(
        Some(&AgentEvent::ToolCallStart {
            id: "t2".to_owned(),
            name: "read".to_owned(),
            arguments: json!({}),
            summary: None,
        }),
        &active_turn
    ));
    assert!(!is_today_cost_agent_trigger(
        Some(&AgentEvent::TextDelta("hi".to_owned())),
        &active_turn
    ));
}

#[tokio::test]
async fn today_cost_side_team_and_restart_triggers() {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = mock_stats_today_plugin("ox-plugin-stats", Arc::clone(&calls), None, vec![]).await;
    let mut app = test_app()
        .with_statusline(today_statusline_config())
        .with_plugins(vec![plugin]);
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);

    // Drain initial startup fetch.
    let init = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("startup fetch")
        .expect("event");
    handle_background_event(init, &mut app, &mut state, &mut host);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);

    // Side chat Done and Error trigger refreshes.
    for side_event in [
        AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            messages: Vec::new(),
        },
        AgentEvent::Error("side err".to_owned()),
    ] {
        handle_side_select(
            Some(side_event),
            &mut app,
            &mut state,
            &mut host,
            redraw_timer.as_mut(),
        );
        assert!(state.today_cost.in_flight);
        let ev = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
            .await
            .expect("side fetch")
            .expect("event");
        handle_background_event(ev, &mut app, &mut state, &mut host);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // TeamEvent::TurnCost alone does not trigger before TurnEnd, whereas post-TurnEnd events do.
    handle_team_select(
        Some(TeamEvent::TurnCost {
            name: "worker".to_owned(),
            cost_micros: 100_000,
        }),
        &mut app,
        &mut state,
        redraw_timer.as_mut(),
    );
    assert!(!state.today_cost.in_flight);

    for team_event in [
        TeamEvent::AgentEvent {
            name: "worker".to_owned(),
            event: AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 1,
                messages: Vec::new(),
            },
        },
        TeamEvent::StateChanged {
            name: "worker".to_owned(),
            model: "test-model".to_owned(),
            state: TeammateState::Waiting,
            turns: 1,
            session_id: None,
        },
    ] {
        handle_team_select(
            Some(team_event),
            &mut app,
            &mut state,
            redraw_timer.as_mut(),
        );
        assert!(state.today_cost.in_flight);
        let ev = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
            .await
            .expect("team fetch")
            .expect("event");
        handle_background_event(ev, &mut app, &mut state, &mut host);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);

    // PluginLifecycleEvent::Restarted triggers a refresh.
    handle_plugin_lifecycle_select(
        Some(PluginLifecycleEvent::Restarted {
            plugin: "ox-plugin-stats".to_owned(),
        }),
        &mut app,
        &mut state,
        &mut host,
    );
    assert!(state.today_cost.in_flight);
    let ev = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("restart fetch")
        .expect("event");
    handle_background_event(ev, &mut app, &mut state, &mut host);
    assert_eq!(calls.load(Ordering::SeqCst), 6);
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
        responses.into_iter().collect::<VecDeque<_>>(),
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

fn today_statusline_config() -> StatusLineConfig {
    toml::from_str(indoc! {r#"
        [cost]
        mode = "session_and_today"
    "#})
    .expect("parse today statusline config")
}
