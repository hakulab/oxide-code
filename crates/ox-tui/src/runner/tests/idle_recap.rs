use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::bail;
use crossterm::event::{Event, KeyCode};
use futures_util::{Stream, stream};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::compaction::{CompactionMetadata, CompactionOutcome, CompactionTrigger};
use ox_core::message::Message;
use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode};
use ox_core::session::SessionStore;
use ox_core::sqlite::now_millis;
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::{Notify, mpsc};

use super::super::actions::{apply_compact_outcome, apply_recap_outcome, spawn_recap};
use super::super::recap::{RECAP_NOTICE_KEY, is_session_older_than};
use super::super::{
    ActiveBackgroundOp, BackgroundEvent, CompactOutcome, CompactPrepared, LoopState,
    PluginCommandOutcome, RecapOutcome, handle_background_event, idle_compaction_deadline,
    run_loop,
};
use super::TestHost;
use crate::app::TranscriptEntry;
use crate::style::config::TuiConfig;
use crate::test_support::{key, test_app};

#[tokio::test(start_paused = true)]
async fn idle_auto_compaction_runs_once_per_window_and_respects_keep_recent() {
    let mut app = test_app().with_messages(sample_history());
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&compact_calls);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let host = TestHost {
        idle_compaction_config: Some((Duration::from_mins(1), 0)),
        start_compact: Box::new(move |messages, _trigger, _focus, _cancel| {
            let calls = Arc::clone(&calls_ref);
            Some(Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let kept = vec![
                    mock_compaction_summary_message(),
                    messages
                        .last()
                        .cloned()
                        .unwrap_or_else(|| Message::user("tail")),
                ];
                Some(Ok(CompactPrepared::Mock {
                    original_messages: messages,
                    next_messages: kept,
                    outcome: mock_compaction_outcome(),
                }))
            }))
        }),
        ..TestHost::default()
    };

    let driver = async {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(
            compact_calls.load(Ordering::SeqCst),
            1,
            "idle compaction must trigger once after idle_timeout_secs"
        );

        // Staying idle in the same window must not compact a second time.
        tokio::time::advance(Duration::from_mins(3)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            compact_calls.load(Ordering::SeqCst),
            1,
            "idle compaction must run at most once per idle window"
        );

        drop(ev_tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver,
    );
    loop_res.expect("run_loop should exit cleanly");
    assert_eq!(
        app.messages().len(),
        2,
        "compacted messages should be committed"
    );
    assert!(
        app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::CompactionSummary { .. })),
        "transcript should record compaction summary"
    );

    // History within keep_recent_tokens must not trigger idle compaction.
    let mut small_app = test_app().with_messages(sample_history());
    let skipped_calls = Arc::new(AtomicUsize::new(0));
    let skipped_ref = Arc::clone(&skipped_calls);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let host = TestHost {
        idle_compaction_config: Some((Duration::from_secs(30), 100_000)),
        start_compact: Box::new(move |_, _, _, _| {
            skipped_ref.fetch_add(1, Ordering::SeqCst);
            None
        }),
        ..TestHost::default()
    };
    let driver = async {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_mins(1)).await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    };
    let (res, ()) = tokio::join!(
        run_loop(
            &mut terminal,
            &mut small_app,
            &mut events,
            &mut signals,
            host
        ),
        driver,
    );
    res.expect("run_loop should exit cleanly");
    assert_eq!(
        skipped_calls.load(Ordering::SeqCst),
        0,
        "idle compaction must not run when history fits within keep_recent_tokens"
    );
}

#[tokio::test(start_paused = true)]
async fn idle_auto_compaction_cancels_immediately_on_user_input() {
    let mut cancel_app = test_app().with_messages(sample_history());
    let original_messages = cancel_app.messages().to_vec();
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_ref = Arc::clone(&was_cancelled);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
    let host = TestHost {
        idle_compaction_config: Some((Duration::from_secs(30), 0)),
        start_compact: Box::new(move |_, _, _, cancel| {
            let started = Arc::clone(&started_ref);
            let cancelled = Arc::clone(&cancelled_ref);
            Some(Box::pin(async move {
                started.notify_one();
                cancel.cancelled().await;
                cancelled.store(true, Ordering::SeqCst);
                None
            }))
        }),
        ..TestHost::default()
    };
    let driver = async {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(31)).await;
        started.notified().await;
        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Char('h')))));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            was_cancelled.load(Ordering::SeqCst),
            "typing must immediately cancel in-flight idle compaction"
        );
        drop(ev_tx);
    };
    let (res, ()) = tokio::join!(
        run_loop(
            &mut terminal,
            &mut cancel_app,
            &mut events,
            &mut signals,
            host
        ),
        driver,
    );
    res.expect("run_loop should exit cleanly");
    assert_eq!(
        cancel_app.messages(),
        original_messages.as_slice(),
        "cancelled idle compaction must leave conversation history intact"
    );
    assert_eq!(cancel_app.input(), "h");
}

#[test]
fn rewind_picker_defers_idle_compaction_and_discards_in_flight_results() {
    let mut app = test_app().with_messages(sample_history());
    let mut host = TestHost::<TestBackend> {
        idle_compaction_config: Some((Duration::from_mins(1), 0)),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 16), &mut app, &host);
    assert!(idle_compaction_deadline(&app, &state, &host).is_some());
    let (generation, _) = state.active_idle_compact.start();
    app.set_input("/rewind".into());
    app.handle_key(key(KeyCode::Enter));

    handle_background_event(
        BackgroundEvent::Compact(Box::new(CompactOutcome {
            generation,
            manual: false,
            result: Ok(CompactPrepared::Mock {
                original_messages: sample_history(),
                next_messages: vec![Message::user("summary")],
                outcome: mock_compaction_outcome(),
            }),
        })),
        &mut app,
        &mut state,
        &mut host,
    );

    assert_eq!(app.messages(), sample_history());
    assert!(idle_compaction_deadline(&app, &state, &host).is_none());
    app.handle_key(key(KeyCode::Esc));
    assert!(idle_compaction_deadline(&app, &state, &host).is_some());
}

#[tokio::test]
async fn stale_idle_compaction_outcome_is_discarded_when_history_diverges() {
    let original = sample_history();
    let mut app = test_app().with_messages(original.clone());
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 16), &mut app, &host);
    let (generation, _cancel) = state.active_idle_compact.start();

    // Simulate a non-keyboard history mutation (for example a shell injection or mailbox turn)
    // landing before the background idle compaction outcome is applied.
    _ = app.submit_user_message("newer message arrived".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        messages: app.messages().to_vec(),
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
    });
    let expected_messages = app.messages().to_vec();

    apply_compact_outcome(
        &mut app,
        CompactOutcome {
            generation,
            manual: false,
            result: Ok(CompactPrepared::Mock {
                original_messages: original,
                next_messages: vec![Message::user(
                    "<compaction-summary>\nstale\n</compaction-summary>",
                )],
                outcome: mock_compaction_outcome(),
            }),
        },
        &mut state,
        &mut host,
    );

    assert_eq!(
        app.messages(),
        expected_messages.as_slice(),
        "stale idle compaction must not overwrite newer conversation history"
    );
    assert!(
        !app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::CompactionSummary { .. })),
        "stale idle compaction must not emit a compaction summary card"
    );
}

#[tokio::test(start_paused = true)]
async fn clear_cancels_in_flight_recap_and_dismisses_loading_notice() {
    let mut app = test_app().with_messages(sample_history());
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_ref = Arc::clone(&was_cancelled);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let host = TestHost {
        start_complete: Box::new(move |_params, cancel| {
            let started = Arc::clone(&started_ref);
            let cancelled = Arc::clone(&cancelled_ref);
            Some(Box::pin(async move {
                started.notify_one();
                cancel.cancelled().await;
                cancelled.store(true, Ordering::SeqCst);
                None
            }))
        }),
        ..TestHost::default()
    };

    let driver = async {
        tokio::task::yield_now().await;
        let mut cmd_events = Vec::new();
        push_command_events(&mut cmd_events, "/recap");
        for ev in cmd_events {
            _ = ev_tx.send(ev);
        }
        started.notified().await;

        let mut clear_events = Vec::new();
        push_command_events(&mut clear_events, "/clear");
        for ev in clear_events {
            _ = ev_tx.send(ev);
        }
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    };

    let (res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver,
    );
    res.expect("run_loop should exit cleanly");
    assert!(
        was_cancelled.load(Ordering::SeqCst),
        "/clear must cancel in-flight recap"
    );
    assert!(
        app.notices().get(RECAP_NOTICE_KEY).is_none(),
        "cancelling /recap must clear the loading notice"
    );
}

#[tokio::test(start_paused = true)]
async fn manual_and_lazy_on_return_recap_use_host_complete_without_mutating_history() {
    let mut cfg = TuiConfig::default();
    cfg.recap.idle_secs = Some(120);
    cfg.recap.profile = Some("fast".into());

    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(sample_history());
    let original_messages = app.messages().to_vec();
    let recorded_params: Arc<Mutex<Vec<HostCompleteParams>>> = Arc::new(Mutex::new(Vec::new()));
    let params_ref = Arc::clone(&recorded_params);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let host = TestHost {
        start_complete: Box::new(move |params, _cancel| {
            let recorded = Arc::clone(&params_ref);
            Some(Box::pin(async move {
                recorded.lock().unwrap().push(params);
                Some(Ok(HostCompleteResult {
                    content: "- Goal: caching\n- Next: verify tests".into(),
                    stop_reason: None,
                }))
            }))
        }),
        ..TestHost::default()
    };

    let driver = async {
        tokio::task::yield_now().await;

        // 1. Manual /recap dispatches host/complete with profile override.
        let mut cmd_events = Vec::new();
        push_command_events(&mut cmd_events, "/recap");
        for ev in cmd_events {
            _ = ev_tx.send(ev);
        }
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // 2. FocusGained after recap_idle_secs triggers lazy on-return recap once.
        tokio::time::advance(Duration::from_secs(125)).await;
        _ = ev_tx.send(Ok(Event::FocusGained));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // A second FocusGained in the same idle window must not re-trigger.
        _ = ev_tx.send(Ok(Event::FocusGained));
        tokio::task::yield_now().await;

        // 3. After activity resets the window, first keystroke after recap_idle_secs triggers
        // recap while preserving the typed character in the composer.
        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Char('a')))));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(130)).await;
        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Char('b')))));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        drop(ev_tx);
    };

    let (res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver,
    );
    res.expect("run_loop should exit cleanly");

    let calls = recorded_params.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "expected manual /recap + FocusGained + first-keystroke recaps"
    );
    assert!(
        calls.iter().all(|p| p.profile.as_deref() == Some("fast")),
        "recap calls must forward configured profile override"
    );
    assert_eq!(
        app.messages(),
        original_messages.as_slice(),
        "recaps must never mutate LLM conversation history"
    );
    let recap_cards = app
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::Recap { .. }))
        .count();
    assert_eq!(recap_cards, 3);
    assert_eq!(
        app.input(),
        "ab",
        "lazy keystroke recap must preserve typed input"
    );
}

#[tokio::test(start_paused = true)]
async fn resume_of_older_session_triggers_opt_in_recap() {
    let now_ms = now_millis();
    assert!(is_session_older_than(
        now_ms - 600_000,
        now_ms,
        Duration::from_mins(5)
    ));
    assert!(!is_session_older_than(
        now_ms - 10_000,
        now_ms,
        Duration::from_mins(5)
    ));

    let (store, old_id, fresh_id) = seed_old_and_fresh_sessions();
    let mut cfg = TuiConfig::default();
    cfg.recap.idle_secs = Some(3600);
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_session_store(Arc::clone(&store));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let store_for_switch = Arc::clone(&store);
    let fresh_switched = Arc::new(tokio::sync::Notify::new());
    let fresh_switched_ref = Arc::clone(&fresh_switched);
    let fresh_id_for_switch = fresh_id.clone();
    let recap_done = Arc::new(tokio::sync::Notify::new());
    let recap_done_ref = Arc::clone(&recap_done);
    let host = TestHost {
        switch_session: Box::new(move |sid| {
            let guard = store_for_switch.lock().unwrap();
            let result = Ok(guard.load_hydrated_active_history(sid)?);
            if sid == fresh_id_for_switch {
                fresh_switched_ref.notify_one();
            }
            result
        }),
        start_complete: Box::new(move |_params, _cancel| {
            let calls = Arc::clone(&calls_ref);
            let recap_done = Arc::clone(&recap_done_ref);
            Some(Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                recap_done.notify_one();
                Some(Ok(HostCompleteResult {
                    content: "- Resumed summary".into(),
                    stop_reason: None,
                }))
            }))
        }),
        ..TestHost::default()
    };

    let driver = async {
        tokio::task::yield_now().await;
        let mut fresh_events = Vec::new();
        push_command_events(&mut fresh_events, &format!("/resume {fresh_id}"));
        for ev in fresh_events {
            _ = ev_tx.send(ev);
        }
        fresh_switched.notified().await;
        tokio::task::yield_now().await;

        let mut old_events = Vec::new();
        push_command_events(&mut old_events, &format!("/resume {old_id}"));
        for ev in old_events {
            _ = ev_tx.send(ev);
        }
        recap_done.notified().await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    };

    let (res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver,
    );
    res.expect("run_loop should exit cleanly");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "resuming an older session must trigger recap once while a fresh session must not"
    );
    assert!(
        app.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Recap { content } if content == "- Resumed summary"
        )),
        "resuming an older session must render a read-only recap card"
    );
}

#[tokio::test(start_paused = true)]
async fn failed_resume_does_not_trigger_old_session_recap() {
    let (store, old_id, _fresh_id) = seed_old_and_fresh_sessions();
    let mut cfg = TuiConfig::default();
    cfg.recap.idle_secs = Some(3600);
    let mut fail_app = test_app()
        .with_tui_config(cfg)
        .with_session_store(Arc::clone(&store));
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let fail_calls_ref = Arc::clone(&fail_calls);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
    let fail_host = TestHost {
        switch_session: Box::new(|_| bail!("simulated switch failure")),
        start_complete: Box::new(move |_params, _cancel| {
            fail_calls_ref.fetch_add(1, Ordering::SeqCst);
            None
        }),
        ..TestHost::default()
    };
    let driver = async {
        tokio::task::yield_now().await;
        let mut cmd_events = Vec::new();
        push_command_events(&mut cmd_events, &format!("/resume {old_id}"));
        for ev in cmd_events {
            _ = ev_tx.send(ev);
        }
        tokio::task::yield_now().await;
        drop(ev_tx);
    };
    let (res, ()) = tokio::join!(
        run_loop(
            &mut terminal,
            &mut fail_app,
            &mut events,
            &mut signals,
            fail_host
        ),
        driver,
    );
    res.expect("run_loop should exit cleanly");
    assert_eq!(
        fail_calls.load(Ordering::SeqCst),
        0,
        "failed /resume must not trigger an old-session recap"
    );
}

#[test]
fn manual_recap_reports_unavailable_empty_and_error_outcomes() {
    let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

    // Unavailable host: manual /recap reports system message and leaves no loading notice.
    let mut app = test_app().with_messages(sample_history());
    let mut active_recap = ActiveBackgroundOp::default();
    let mut unavailable_host = TestHost::<TestBackend>::default();
    spawn_recap(
        &mut app,
        &mut active_recap,
        &mut unavailable_host,
        &bg_tx,
        true,
    );
    assert!(!active_recap.is_active());
    assert!(app.notices().get(RECAP_NOTICE_KEY).is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Recap is unavailable for this host."
    ));

    // Manual empty response and provider error push system messages and clear loading notice.
    let mut app = test_app().with_messages(sample_history());
    let mut active_recap = ActiveBackgroundOp::default();
    let (gen1, _tok1) = active_recap.start();
    app.notices_mut().upsert(crate::notices::Notice::new(
        RECAP_NOTICE_KEY,
        crate::notices::NoticeSeverity::Info,
        "Generating session recap...",
    ));
    apply_recap_outcome(
        &mut app,
        RecapOutcome {
            generation: gen1,
            manual: true,
            result: Ok(HostCompleteResult {
                content: "   \n ".into(),
                stop_reason: None,
            }),
        },
        &mut active_recap,
    );
    assert!(app.notices().get(RECAP_NOTICE_KEY).is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Recap returned an empty response."
    ));

    let (gen2, _tok2) = active_recap.start();
    apply_recap_outcome(
        &mut app,
        RecapOutcome {
            generation: gen2,
            manual: true,
            result: Err("provider 503".into()),
        },
        &mut active_recap,
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "recap failed: provider 503"
    ));
}

#[test]
fn auto_recap_silently_ignores_empty_error_and_stale_outcomes() {
    let mut auto_app = test_app().with_messages(sample_history());
    let before_entries = auto_app.entries().len();
    let mut auto_recap = ActiveBackgroundOp::default();

    let (gen_empty, _) = auto_recap.start();
    apply_recap_outcome(
        &mut auto_app,
        RecapOutcome {
            generation: gen_empty,
            manual: false,
            result: Ok(HostCompleteResult {
                content: " \t ".into(),
                stop_reason: None,
            }),
        },
        &mut auto_recap,
    );

    let (gen_err, _) = auto_recap.start();
    apply_recap_outcome(
        &mut auto_app,
        RecapOutcome {
            generation: gen_err,
            manual: false,
            result: Err("timeout".into()),
        },
        &mut auto_recap,
    );

    let (gen_live, _) = auto_recap.start();
    apply_recap_outcome(
        &mut auto_app,
        RecapOutcome {
            generation: gen_live.wrapping_add(99),
            manual: false,
            result: Ok(HostCompleteResult {
                content: "- Stale summary".into(),
                stop_reason: None,
            }),
        },
        &mut auto_recap,
    );
    assert!(
        auto_recap.is_active(),
        "stale recap outcome must not clear a newer active generation"
    );
    assert_eq!(
        auto_app.entries().len(),
        before_entries,
        "automatic empty, error, and stale recap outcomes must not add transcript entries"
    );
}

#[tokio::test(start_paused = true)]
async fn paste_after_idle_triggers_recap_once_and_inserts_text() {
    let mut cfg = TuiConfig::default();
    cfg.recap.idle_secs = Some(120);
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(sample_history());
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let host = TestHost {
        start_complete: Box::new(move |_params, _cancel| {
            let calls = Arc::clone(&calls_ref);
            Some(Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(Ok(HostCompleteResult {
                    content: "- Paste return summary".into(),
                    stop_reason: None,
                }))
            }))
        }),
        ..TestHost::default()
    };

    let driver = async {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(125)).await;
        _ = ev_tx.send(Ok(Event::Paste("pasted snippet".into())));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        _ = ev_tx.send(Ok(Event::Paste(" more".into())));
        tokio::task::yield_now().await;
        drop(ev_tx);
    };

    let (res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver,
    );
    res.expect("run_loop should exit cleanly");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "idle paste must trigger on-return recap once"
    );
    assert_eq!(app.input(), "pasted snippet more");
    assert!(
        app.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Recap { content } if content == "- Paste return summary"
        )),
        "idle paste must render the read-only recap card"
    );
}

#[tokio::test]
async fn plugin_prompt_command_cancels_active_idle_compaction() {
    let mut app = test_app().with_messages(sample_history());
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 16), &mut app, &host);
    let (_gen, cancel_token) = state.active_idle_compact.start();

    handle_background_event(
        BackgroundEvent::PluginCommand(Box::new(PluginCommandOutcome {
            plugin: "demo".into(),
            command: "prompt".into(),
            args: String::new(),
            viewport: (80, 16),
            resize_generation: None,
            parsed_view: None,
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: "run follow-up".into(),
                description: None,
                mode: PluginCommandOutputMode::Prompt,
                view: None,
                manifest: None,
            }),
        })),
        &mut app,
        &mut state,
        &mut host,
    );

    assert!(
        cancel_token.is_cancelled(),
        "prompt-mode plugin command must cancel active idle compaction"
    );
    assert!(!state.active_idle_compact.is_active());
}

#[tokio::test(start_paused = true)]
async fn prompt_submission_cancels_in_flight_recap_and_dismisses_loading_notice() {
    let mut app = test_app().with_messages(sample_history());
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_ref = Arc::clone(&was_cancelled);
    let turn_started = Arc::new(Notify::new());
    let turn_started_ref = Arc::clone(&turn_started);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut events = channel_event_stream(ev_rx);
    let mut signals = stream::pending();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

    let host = TestHost {
        start_complete: Box::new(move |_params, cancel| {
            let started = Arc::clone(&started_ref);
            let cancelled = Arc::clone(&cancelled_ref);
            Some(Box::pin(async move {
                started.notify_one();
                cancel.cancelled().await;
                cancelled.store(true, Ordering::SeqCst);
                None
            }))
        }),
        start_turn: Box::new(move |_messages, _steering, _cancel| {
            turn_started_ref.notify_one();
            Box::pin(stream::empty())
        }),
        ..TestHost::default()
    };

    let drive = async {
        tokio::task::yield_now().await;
        let mut recap_events = Vec::new();
        push_command_events(&mut recap_events, "/recap");
        for ev in recap_events {
            _ = ev_tx.send(ev);
        }
        started.notified().await;

        let mut submit_events = Vec::new();
        push_command_events(&mut submit_events, "continue work");
        for ev in submit_events {
            _ = ev_tx.send(ev);
        }
        turn_started.notified().await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        drive
    );
    loop_res.expect("loop exits cleanly");

    assert!(
        was_cancelled.load(Ordering::SeqCst),
        "submitting a prompt must cancel any in-flight recap"
    );
    assert!(
        app.notices().primary().is_none(),
        "cancelling recap on prompt submission must dismiss its loading notice"
    );
    assert!(
        !app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Recap { .. })),
        "cancelled recap must not emit a recap card"
    );
}

#[test]
fn non_manual_recap_is_ignored_while_agent_is_busy() {
    let mut app = test_app().with_messages(sample_history());
    _ = app.submit_user_message("in-flight turn".into(), Vec::new());
    assert!(app.is_busy());

    let mut active_recap = ActiveBackgroundOp::default();
    let spawn_called = Arc::new(AtomicBool::new(false));
    let spawn_called_ref = Arc::clone(&spawn_called);
    let mut host = TestHost::<TestBackend> {
        start_complete: Box::new(move |_params, _cancel| {
            spawn_called_ref.store(true, Ordering::SeqCst);
            None
        }),
        ..TestHost::default()
    };
    let (tx, _rx) = mpsc::unbounded_channel();

    super::super::actions::spawn_recap(&mut app, &mut active_recap, &mut host, &tx, false);
    assert!(
        !spawn_called.load(Ordering::SeqCst),
        "auto recap must not spawn while the agent is busy"
    );
    assert!(!active_recap.is_active());

    let (generation, _cancel) = active_recap.start();
    apply_recap_outcome(
        &mut app,
        RecapOutcome {
            generation,
            manual: false,
            result: Ok(HostCompleteResult {
                content: "- Stale auto recap".into(),
                stop_reason: None,
            }),
        },
        &mut active_recap,
    );
    assert!(
        !app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Recap { .. })),
        "auto recap outcome must be discarded while the agent is busy"
    );
}

fn channel_event_stream(
    rx: mpsc::UnboundedReceiver<io::Result<Event>>,
) -> Pin<Box<dyn Stream<Item = io::Result<Event>> + Send>> {
    Box::pin(stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item, rx))
    }))
}

fn push_command_events(out: &mut Vec<io::Result<Event>>, text: &str) {
    for ch in text.chars() {
        out.push(Ok(Event::Key(key(KeyCode::Char(ch)))));
    }
    out.push(Ok(Event::Key(key(KeyCode::Enter))));
}

fn sample_history() -> Vec<Message> {
    vec![
        Message::user("first user turn about architecture"),
        Message::assistant("first assistant reply"),
        Message::user("second user turn about caching"),
        Message::assistant("second assistant reply"),
    ]
}

fn mock_compaction_summary_message() -> Message {
    Message::user("<compaction-summary>\nIdle compacted.\n</compaction-summary>").with_compaction(
        CompactionMetadata {
            summary: "Idle compacted.".into(),
            ..CompactionMetadata::default()
        },
    )
}

fn mock_compaction_outcome() -> CompactionOutcome {
    CompactionOutcome {
        before_messages: 4,
        after_messages: 2,
        compacted_prefix_len: 2,
        summary: "<compaction-summary>\nIdle compacted.\n</compaction-summary>".into(),
        metadata: CompactionMetadata {
            summary: "Idle compacted.".into(),
            ..CompactionMetadata::default()
        },
        trigger: CompactionTrigger::Auto,
        active_skills: Vec::new(),
    }
}

fn seed_old_and_fresh_sessions() -> (Arc<Mutex<SessionStore>>, String, String) {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let now_ms = now_millis();
    let (old_id, fresh_id) = {
        let guard = store.lock().unwrap();
        let old = guard
            .create_session("session-old-1", "Old session", "test-model", "/tmp/work")
            .expect("create old session");
        guard
            .append_message(&old.id, &Message::user("old prompt"))
            .expect("append user");
        guard
            .append_message(&old.id, &Message::assistant("old answer"))
            .expect("append assistant");
        guard
            .set_updated_at(&old.id, now_ms - 7_200_000)
            .expect("backdate old session");

        let fresh = guard
            .create_session(
                "session-fresh-1",
                "Fresh session",
                "test-model",
                "/tmp/work",
            )
            .expect("create fresh session");
        guard
            .append_message(&fresh.id, &Message::user("fresh prompt"))
            .expect("append user");
        guard
            .append_message(&fresh.id, &Message::assistant("fresh answer"))
            .expect("append assistant");
        (old.id, fresh.id)
    };
    (store, old_id, fresh_id)
}
