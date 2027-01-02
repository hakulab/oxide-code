use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail};
use crossterm::event::{Event, KeyCode};
use futures_util::{StreamExt as _, stream};
use indoc::indoc;
use ox_core::agent::{
    AgentEvent, AgentStopReason, CancellationToken, RunOptions, SteeringMode, steering_channel,
};
use ox_core::catalog::{CatalogSources, ModelCatalog};
use ox_core::client::{ClientError, ReasoningEffort, StopReason, Wire};
use ox_core::compaction::{CompactionMetadata, CompactionOutcome, CompactionTrigger};
use ox_core::mailbox::{AgentMailbox, PeerMessage, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::session::{
    DEFAULT_SESSION_TITLE, ForkPoint, INTERACTIVE_PLACEHOLDER_TITLE, SessionArchiveFilter,
    SessionStore,
};
use ox_core::subagent::{AgentSpawner, ConfigModelResolver, ModelResolution, ResolvedModelTarget};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, SessionSeed, error_turn, text_turn, tool_call_turn,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;

use super::super::{
    ActiveTurn, AgentHost, CompactOutcome, CompactPrepared, RunnerHost as _, TurnPersistence,
    ensure_agent_session, handle_agent_event, persist_agent_turn_messages, rewind_agent_session,
    run_loop, start_mailbox_turn, switch_agent_session,
};
use super::{TestHost, fork_from_store, run_loop_with_noop_handlers, test_forked_session};
use crate::app::{App, AppAction, PluginLoadKind, TranscriptEntry};
use crate::notices::NoticeSeverity;
use crate::style::config::TuiConfig;
use crate::test_support::{key, test_app, test_app_with_sessions};

#[tokio::test]
async fn run_loop_failing_sqlite_rewind_leaves_transcript_and_composer_intact() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let messages = vec![
        Message::user("first"),
        Message::assistant("reply 1"),
        Message::user("second"),
        Message::assistant("reply 2"),
    ];
    let (app, store) =
        test_app_with_sessions([SessionSeed::new("s-rewind").messages(messages.clone())]);
    let mut app = app
        .with_session_id("s-rewind")
        .with_messages(messages.clone());
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .build()
            .with_session(Arc::clone(&store), "s-rewind"),
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    app.set_input("/rewind".into());
    _ = app.handle_key(key(KeyCode::Enter));
    app.set_input("unfinished draft".into());
    let entries = app.entries().to_vec();
    store
        .lock()
        .expect("lock store")
        .delete_session("s-rewind")
        .expect("delete open session");
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    let mut signals = stream::pending();
    let host = TestHost::<TestBackend> {
        on_rewind_async: Some(Box::new(|turn_index| {
            let agent = &agent;
            Box::pin(async move {
                let mut guard = agent.lock().await;
                rewind_agent_session(&mut guard, turn_index).await
            })
        })),
        ..TestHost::default()
    };

    run_loop(&mut terminal, &mut app, &mut events, &mut signals, host)
        .await
        .expect("run_loop should handle failed rewind");

    assert_eq!(app.messages(), messages);
    assert_eq!(app.entries(), entries);
    assert_eq!(app.input(), "unfinished draft");
    let notice = app.notices().primary().expect("rewind error");
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert!(notice.message.starts_with("Failed to rewind session:"));
}

#[tokio::test]
async fn run_loop_rewinds_a_failed_prompt_locally_then_rewinds_the_persisted_turn() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let saved = vec![Message::user("first"), Message::assistant("reply 1")];
    let (app, store) =
        test_app_with_sessions([SessionSeed::new("s-rewind").messages(saved.clone())]);
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .build()
            .with_session(Arc::clone(&store), "s-rewind"),
    );
    let mut app = app.with_session_id("s-rewind").with_messages(saved.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "second");
    let mut tx_after_error = Some(tx);
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let reset_count = Arc::new(AtomicUsize::new(0));
    let reset_count_hook = Arc::clone(&reset_count);
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(move |_, _, _| {
            let sender = tx_after_error.take().expect("event sender");
            Box::pin(stream::once(async move {
                send_input_line(&sender, "/rewind");
                sender
                    .send(Ok(Event::Key(key(KeyCode::Enter))))
                    .expect("confirm local rewind");
                drop(sender);
                AgentEvent::Error("connection lost".into())
            }))
        }),
        on_rewind_async: Some(Box::new(|turn_index| {
            let agent = &agent;
            Box::pin(async move {
                let mut guard = agent.lock().await;
                rewind_agent_session(&mut guard, turn_index).await
            })
        })),
        on_reset_context_fill: Box::new(move || {
            reset_count_hook.fetch_add(1, Ordering::Relaxed);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should rewind unpersisted prompt");

    assert_eq!(reset_count.load(Ordering::Relaxed), 1);
    assert_eq!(app.messages(), saved.as_slice());
    assert_eq!(app.input(), "second");
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages("s-rewind")
            .expect("load session after local rewind"),
        saved
    );

    app.set_input("/rewind".into());
    let mut rewind_saved = stream::iter([
        Ok(Event::Key(key(KeyCode::Enter))),
        Ok(Event::Key(key(KeyCode::Enter))),
    ]);
    let mut rewind_signals = stream::pending();
    let rewind_host = TestHost::<TestBackend> {
        on_rewind_async: Some(Box::new(|turn_index| {
            let agent = &agent;
            Box::pin(async move {
                let mut guard = agent.lock().await;
                rewind_agent_session(&mut guard, turn_index).await
            })
        })),
        ..TestHost::default()
    };
    run_loop(
        &mut terminal,
        &mut app,
        &mut rewind_saved,
        &mut rewind_signals,
        rewind_host,
    )
    .await
    .expect("run_loop should rewind persisted turn");

    assert_eq!(app.messages(), []);
    assert_eq!(app.input(), "first");
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages("s-rewind")
            .expect("load rewound session"),
        [] as [Message; 0]
    );
}

#[tokio::test]
async fn rewind_agent_session_surfaces_invalid_rewind_target() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = SessionSeed::new("s-rewind")
        .messages([Message::user("only"), Message::assistant("reply")])
        .into_shared_store();
    let mut agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_session(store, "s-rewind");

    let err = rewind_agent_session(&mut agent, 3)
        .await
        .expect_err("out-of-range turn should fail");

    assert!(
        err.contains("rewind"),
        "expected rewind target error, got: {err}"
    );
}

#[tokio::test]
async fn run_loop_handles_fork_ok_none_and_error() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app().with_messages(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ]);

    let mut raw_events = Vec::new();
    for cmd in ["/fork 1", "/fork", "/fork"] {
        for ch in cmd.chars() {
            raw_events.push(Ok(Event::Key(key(ch))));
        }
        raw_events.push(Ok(Event::Key(key(KeyCode::Enter))));
    }
    let mut events = futures_util::stream::iter(raw_events);

    let mut signals = futures_util::stream::pending();
    let mut call_idx = 0usize;
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            fork_session: Box::new(|source_id, at, title| {
                let current = call_idx;
                call_idx += 1;
                match current {
                    0 => {
                        assert_eq!(source_id, None);
                        assert_eq!(at, ForkPoint::ActiveUserTurn(0));
                        assert_eq!(title, None);
                        Ok(Some(test_forked_session(
                            "fork-1",
                            vec![Message::user("turn 0")],
                        )))
                    }
                    1 => Ok(None),
                    _ => Err(anyhow!("sqlite busy")),
                }
            }),
            switch_session: Box::new(|sid| {
                assert_eq!(sid, "fork-1");
                Ok((vec![Message::user("turn 0")], false))
            }),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    assert_eq!(app.messages(), &[Message::user("turn 0")]);
    let system_msgs: Vec<&str> = app
        .entries()
        .iter()
        .filter_map(|e| match e {
            crate::app::TranscriptEntry::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        system_msgs
            .iter()
            .any(|s| s.contains("Forked session -> fork-1"))
    );
    assert!(system_msgs.iter().any(|s| s.contains("cannot fork")));
    assert!(
        system_msgs
            .iter()
            .any(|s| s.contains("fork failed: sqlite busy"))
    );
}

#[tokio::test]
async fn resume_requires_closing_an_open_side_chat_before_switching_to_it() {
    let mut app = test_app().with_session_id("main");
    app.open_side_chat(Some("child".into()), "Side chat".into(), Vec::new(), 0);
    app.unfocus_side_chat();
    app.set_input("/resume child".into());
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);

    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("handle resume");

    assert_eq!(app.session_id(), Some("main"));
    let side = app.side_chat().expect("side chat remains open");
    assert_eq!(side.session_id.as_deref(), Some("child"));
    let notice = app.notices().primary().expect("resume warning");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert!(notice.message.contains("/side close"));
}

#[tokio::test]
async fn head_fork_refreshes_compaction_pointer_and_preserves_live_entries() {
    let (app, store) = test_app_with_sessions([SessionSeed::new("s-src").messages([
        Message::user("old question"),
        Message::assistant("old reply"),
        Message::user("recent question"),
    ])]);
    store
        .lock()
        .unwrap()
        .record_compaction_structured(
            "s-src",
            1,
            &ox_core::session::CompactionInsert {
                summary: "Earlier work.",
                trigger: "manual",
                archived_seq_range: Some((0, 1)),
                ..Default::default()
            },
        )
        .unwrap();
    let live_meta = CompactionMetadata {
        summary: "Live summary.".into(),
        archived_session_id: Some("s-src".into()),
        archived_seq_range: Some((0, 1)),
        ..CompactionMetadata::default()
    };
    let live_summary = ox_core::compaction::render_compaction_summary(&live_meta);
    let mut app = app.with_session_id("s-src").with_messages(vec![
        Message::user(&live_summary).with_compaction(live_meta),
        Message::user("recent question"),
    ]);
    app.push_system_message("live notice");
    app.set_input("/fork".into());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    let mut signals = stream::pending();
    let host = TestHost::<TestBackend> {
        fork_session: Box::new(|_, at, title| fork_from_store(&store, "s-src", at, title)),
        switch_session: Box::new(|id| {
            Ok(store.lock().unwrap().load_hydrated_active_history(id)?)
        }),
        ..TestHost::default()
    };

    run_loop(&mut terminal, &mut app, &mut events, &mut signals, host)
        .await
        .unwrap();

    let id = app.session_id().unwrap();
    assert_ne!(id, "s-src");
    let expected_meta = CompactionMetadata {
        summary: "Live summary.".into(),
        archived_session_id: Some(id.into()),
        archived_seq_range: Some((0, 1)),
        ..CompactionMetadata::default()
    };
    let expected_rendered = ox_core::compaction::render_compaction_summary(&expected_meta);
    assert_eq!(
        app.messages(),
        &[
            Message::user(expected_rendered).with_compaction(expected_meta),
            Message::user("recent question"),
        ]
    );
    assert_eq!(
        &app.entries()[..3],
        &[
            TranscriptEntry::CompactionSummary {
                summary: "Live summary.".into(),
                archived_session_id: Some(id.into()),
                archived_seq_range: Some((0, 1)),
            },
            TranscriptEntry::User("recent question".into()),
            TranscriptEntry::System("live notice".into()),
        ]
    );
}

#[tokio::test]
async fn handle_switch_session_updates_state_and_reports_errors() {
    let mut app = test_app().with_session_id("s-old");

    super::super::handle_switch_session(&mut app, "s-new", &mut |id| {
        assert_eq!(id, "s-new");
        Ok((
            vec![Message::user("hello"), Message::assistant("world")],
            false,
        ))
    })
    .await;
    assert_eq!(app.session_id(), Some("s-new"));
    assert_eq!(
        app.messages(),
        &[Message::user("hello"), Message::assistant("world")]
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Resumed session s-new".into()))
    );

    super::super::handle_switch_session(&mut app, "s-missing", &mut |_| bail!("session not found"))
        .await;
    assert_eq!(app.session_id(), Some("s-new"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to resume session s-missing: session not found")
    ));
}

#[test]
fn handle_fork_session_handles_missing_store_fork_error_switch_error_and_success() {
    let mut no_store_app = test_app();
    let mut disabled_host = TestHost::<TestBackend> {
        switch_session: Box::new(|_| {
            unreachable!("switch_session should not be called without a store")
        }),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut no_store_app,
        "s-src",
        ForkPoint::Head,
        None,
        &mut disabled_host,
    );
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to fork session s-src: session persistence is disabled")
    ));

    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-src")
        .title("Source")
        .message(Message::user("hello"))]);
    app = app.with_session_id("s-src");

    let store_missing = Arc::clone(&store);
    let mut missing_host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_missing, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|_| unreachable!("switch_session should not be called on error")),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut app,
        "s-missing",
        ForkPoint::Head,
        None,
        &mut missing_host,
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to fork session s-missing:")
    ));

    let store_switch_err = Arc::clone(&store);
    let mut switch_err_host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_switch_err, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|_| bail!("switch error")),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut app,
        "s-src",
        ForkPoint::Head,
        None,
        &mut switch_err_host,
    );
    assert_eq!(app.session_id(), Some("s-src"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("but failed to switch: switch error")
    ));

    let mut switched_to = None;
    let store_ok = Arc::clone(&store);
    let mut ok_host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_ok, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|new_id| {
            switched_to = Some(new_id.to_owned());
            Ok((vec![Message::user("hello")], false))
        }),
        ..TestHost::default()
    };
    super::super::handle_fork_session(&mut app, "s-src", ForkPoint::Head, None, &mut ok_host);
    drop(ok_host);
    let new_id = switched_to.expect("switch_session should be called with forked id");
    assert_eq!(app.session_id(), Some(new_id.as_str()));
    assert_eq!(app.messages(), &[Message::user("hello")]);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Forked session s-src -> {new_id}"
        )))
    );
}

#[test]
fn handle_fork_session_before_compaction_switches_into_active_child_session() {
    let (mut app, store) =
        test_app_with_sessions([SessionSeed::new("s-src").title("Source").messages([
            Message::user("hello"),
            Message::assistant("reply"),
            Message::user("after compaction"),
        ])]);
    store
        .lock()
        .expect("lock store")
        .record_compaction(
            "s-src",
            1,
            "<compaction-summary>S1</compaction-summary>",
            "manual",
        )
        .expect("record compaction");
    app = app.with_session_id("s-src");

    let mut epoch_fork_id = None;
    let store_fork = Arc::clone(&store);
    let store_switch = Arc::clone(&store);
    let mut host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_fork, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|new_id| {
            epoch_fork_id = Some(new_id.to_owned());
            let history = store_switch
                .lock()
                .expect("lock store")
                .load_hydrated_active_history(new_id)?;
            Ok(history)
        }),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut app,
        "s-src",
        ForkPoint::BeforeCompaction(1),
        Some("Source (epoch 1)"),
        &mut host,
    );
    drop(host);
    let epoch_id = epoch_fork_id.expect("switch_session should be called with epoch fork id");
    assert_eq!(app.session_id(), Some(epoch_id.as_str()));
    assert_eq!(
        app.messages(),
        &[Message::user("hello"), Message::assistant("reply")]
    );
    let guard = store.lock().expect("lock store");
    let record = guard
        .get_session(&epoch_id)
        .expect("get epoch fork")
        .expect("epoch fork exists");
    assert_eq!(record.title, "Source (epoch 1)");
    assert_eq!(record.parent_session_id.as_deref(), Some("s-src"));
    assert_eq!(record.forked_from_seq, Some(1));
    assert!(
        guard
            .latest_compaction(&epoch_id)
            .expect("compaction")
            .is_none()
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Forked 'Source (epoch 1)' -> {epoch_id}"
        )))
    );
}

#[tokio::test]
async fn agent_session_helpers_cover_rewind_fork_switch_and_detached_paths() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let mut detached = AgentTestBuilder::new(dir.path()).build();
    assert_eq!(rewind_agent_session(&mut detached, 0).await, Ok(()));
    assert!(
        AgentSpawner::from_agent(&detached)
            .fork_session("s-missing", ForkPoint::Head, None)
            .is_err()
    );
    assert!(
        switch_agent_session(&mut detached, None, "s-missing")
            .await
            .expect_err("detached switch should fail")
            .to_string()
            .contains("s-missing")
    );

    let store = SessionSeed::new("s1")
        .title("First")
        .messages([
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
            Message::assistant("a1"),
        ])
        .into_shared_store();
    {
        let guard = store.lock().expect("lock store");
        SessionSeed::new("s2")
            .title("Second")
            .messages([Message::user("u2"), Message::assistant("a2")])
            .seed_into(&guard);
    }

    let mut agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_session(Arc::clone(&store), "s1");

    assert!(rewind_agent_session(&mut agent, 5).await.is_err());
    rewind_agent_session(&mut agent, 1)
        .await
        .expect("rewind before turn 1");
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages("s1")
            .expect("load s1"),
        vec![Message::user("u0"), Message::assistant("a0")]
    );

    let head_fork = AgentSpawner::from_agent(&agent)
        .fork_session("s1", ForkPoint::Head, None)
        .expect("fork at head");
    assert_ne!(head_fork.record.id, "s1");
    assert_eq!(
        head_fork.messages,
        vec![Message::user("u0"), Message::assistant("a0")]
    );
    assert_eq!(agent.session().map(|(_, id)| id), Some("s1"));
    switch_agent_session(&mut agent, Some(&store), &head_fork.record.id)
        .await
        .expect("switch to head fork");
    assert_eq!(
        agent.session().map(|(_, id)| id),
        Some(head_fork.record.id.as_str())
    );

    let turn_fork = AgentSpawner::from_agent(&agent)
        .fork_session(&head_fork.record.id, ForkPoint::UserTurn(0), None)
        .expect("fork at turn 0");
    assert_ne!(turn_fork.record.id, head_fork.record.id);
    assert_eq!(turn_fork.messages, vec![Message::user("u0")]);
    switch_agent_session(&mut agent, Some(&store), &turn_fork.record.id)
        .await
        .expect("switch to turn fork");
    assert_eq!(
        agent.session().map(|(_, id)| id),
        Some(turn_fork.record.id.as_str())
    );

    let switched = switch_agent_session(&mut agent, Some(&store), "s2")
        .await
        .expect("switch to s2");
    assert_eq!(
        switched,
        (vec![Message::user("u2"), Message::assistant("a2")], false)
    );
    assert_eq!(agent.session().map(|(_, id)| id), Some("s2"));

    assert!(
        switch_agent_session(&mut agent, Some(&store), "no-such-session")
            .await
            .expect_err("missing session should fail")
            .to_string()
            .contains("no-such-session")
    );
    assert_eq!(agent.session().map(|(_, id)| id), Some("s2"));
}

#[tokio::test]
async fn handle_switch_and_fork_session_sync_peer_session_handle_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx, _rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let handle = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "s-old",
        dir.path().to_path_buf(),
        Some("Old".to_owned()),
    )
    .expect("start peer handle");

    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-old")
            .title("Old")
            .message(Message::user("old")),
        SessionSeed::new("s-resumed")
            .title("Resumed Title")
            .message(Message::user("resumed")),
    ]);
    app = app.with_session_id("s-old").with_peer_handle(handle);

    super::super::handle_switch_session(&mut app, "s-resumed", &mut |id| {
        assert_eq!(id, "s-resumed");
        Ok((vec![Message::user("resumed")], false))
    })
    .await;
    assert!(!registry.record_path("s-old").exists());
    let resumed_record = registry
        .read_record("s-resumed")
        .expect("read resumed record")
        .expect("resumed record exists");
    assert_eq!(resumed_record.session_id, "s-resumed");
    assert_eq!(resumed_record.title.as_deref(), Some("Resumed Title"));

    let store_fork = Arc::clone(&store);
    let mut host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_fork, source_id.unwrap_or("s-resumed"), at, title)
        }),
        switch_session: Box::new(|_| Ok((vec![Message::user("resumed")], false))),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut app,
        "s-resumed",
        ForkPoint::Head,
        Some("Forked Title"),
        &mut host,
    );
    let forked_id = app.session_id().expect("forked session id").to_owned();
    assert_ne!(forked_id, "s-resumed");
    assert!(!registry.record_path("s-resumed").exists());
    let forked_record = registry
        .read_record(&forked_id)
        .expect("read forked record")
        .expect("forked record exists");
    assert_eq!(forked_record.session_id, forked_id);
    assert_eq!(forked_record.title.as_deref(), Some("Forked Title"));

    if let Some(handle) = app.take_peer_handle() {
        handle.shutdown().await;
    }
}

#[tokio::test]
async fn resume_and_manual_compact_project_compaction_summary_card_identically() {
    let summary_meta = CompactionMetadata {
        summary: "Prior session work summarized.".into(),
        archived_session_id: Some("s-compact".into()),
        archived_seq_range: Some((1, 4)),
        ..CompactionMetadata::default()
    };
    let wrapped_summary = ox_core::compaction::render_compaction_summary(&summary_meta);
    let active_messages = vec![
        Message::user(&wrapped_summary).with_compaction(summary_meta),
        Message::user("recent question"),
        Message::assistant("recent answer"),
    ];
    let expected_prefix = vec![
        TranscriptEntry::CompactionSummary {
            summary: "Prior session work summarized.".into(),
            archived_session_id: Some("s-compact".into()),
            archived_seq_range: Some((1, 4)),
        },
        TranscriptEntry::User("recent question".into()),
        TranscriptEntry::Assistant("recent answer".into()),
    ];

    let mut resumed_app = test_app().with_messages(vec![
        Message::user("stale pre-resume turn"),
        Message::assistant("stale pre-resume reply"),
    ]);
    let resumed_messages = active_messages.clone();

    super::super::handle_switch_session(&mut resumed_app, "s-compact", &mut |id| {
        assert_eq!(id, "s-compact");
        Ok((resumed_messages.clone(), true))
    })
    .await;

    assert_eq!(resumed_app.messages(), active_messages.as_slice());
    assert_eq!(&resumed_app.entries()[..3], expected_prefix.as_slice());
    assert_eq!(
        resumed_app.entries().last(),
        Some(&TranscriptEntry::System("Resumed session s-compact".into()))
    );

    let mut compacted_app = test_app().with_messages(vec![
        Message::user("old turn 1"),
        Message::assistant("old reply 1"),
        Message::user("old turn 2"),
        Message::assistant("old reply 2"),
    ]);

    super::super::actions::apply_compact_result(
        &mut compacted_app,
        Ok((
            active_messages.clone(),
            CompactionOutcome {
                before_messages: 6,
                after_messages: active_messages.len(),
                summary: wrapped_summary.clone(),
                metadata: active_messages[0]
                    .compaction_metadata()
                    .cloned()
                    .unwrap_or_default(),
                trigger: CompactionTrigger::Manual,
                compacted_prefix_len: 4,
                preserved_context_tags: Vec::new(),
            },
        )),
        0,
    );

    assert_eq!(compacted_app.messages(), active_messages.as_slice());
    assert_eq!(&compacted_app.entries()[..3], expected_prefix.as_slice());
    assert!(matches!(
        compacted_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("Compacted context (manual)")
    ));
}

#[tokio::test]
async fn switch_session_and_replacing_fork_reset_usage_context() {
    let usage = ox_core::client::Usage {
        input_tokens: 1_200,
        output_tokens: 300,
        cache_read_tokens: 500,
        ..ox_core::client::Usage::default()
    };

    let mut switch_app = test_app()
        .with_session_id("s-old")
        .with_messages(vec![Message::user("old")]);
    switch_app.apply_agent_event(AgentEvent::TurnUsage(usage));
    assert!(switch_app.latest_context_tokens() > 0);

    super::super::handle_switch_session(&mut switch_app, "s-new", &mut |_| {
        Ok((vec![Message::user("fresh")], false))
    })
    .await;
    assert_eq!(
        switch_app.latest_context_tokens(),
        0,
        "switching sessions must reset stale usage context"
    );

    let (mut resume_app, resume_store) =
        test_app_with_sessions([SessionSeed::new("s-cost").messages([Message::user("saved")])]);
    resume_store
        .lock()
        .expect("lock store")
        .add_session_cost_micros("s-cost", 42_000)
        .expect("seed persisted session cost");
    assert!(
        super::super::handle_switch_session(&mut resume_app, "s-cost", &mut |_| Ok((
            vec![Message::user("saved")],
            false
        )))
        .await
    );
    assert_eq!(
        resume_app.session_cost_micros(),
        Some(42_000),
        "resuming a session must restore its persisted cost"
    );

    let (mut fork_app, store) =
        test_app_with_sessions([SessionSeed::new("s-src").messages([Message::user("hello")])]);
    fork_app = fork_app.with_session_id("s-src");
    fork_app.set_session_cost_micros(Some(42_000));
    fork_app.apply_agent_event(AgentEvent::TurnUsage(usage));
    assert!(fork_app.latest_context_tokens() > 0);
    assert_eq!(fork_app.session_cost_micros(), Some(42_000));

    let store_fork = Arc::clone(&store);
    let mut host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_fork, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|_| Ok((vec![Message::user("hello")], false))),
        ..TestHost::default()
    };
    super::super::handle_fork_session(&mut fork_app, "s-src", ForkPoint::Head, None, &mut host);
    assert_eq!(
        fork_app.latest_context_tokens(),
        0,
        "replacing fork must reset stale usage context"
    );
    assert_eq!(
        fork_app.session_cost_micros(),
        None,
        "replacing fork must reset stale parent session cost"
    );

    let (mut in_place_fork_app, in_place_store) =
        test_app_with_sessions([SessionSeed::new("s-head").messages([Message::user("hello")])]);
    in_place_fork_app = in_place_fork_app.with_session_id("s-head");
    in_place_fork_app.set_session_cost_micros(Some(55_000));
    let in_place_store_fork = Arc::clone(&in_place_store);
    let mut in_place_host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(
                &in_place_store_fork,
                source_id.unwrap_or("s-head"),
                at,
                title,
            )
        }),
        switch_session: Box::new(|_| Ok((vec![Message::user("hello")], true))),
        ..TestHost::default()
    };
    super::super::handle_fork_session(
        &mut in_place_fork_app,
        "s-head",
        ForkPoint::Head,
        None,
        &mut in_place_host,
    );
    assert_eq!(
        in_place_fork_app.session_cost_micros(),
        None,
        "in-place fork at HEAD must sync session cost to the new forked session"
    );
}

#[tokio::test]
async fn run_loop_persists_consecutive_turns_and_starts_a_fresh_session_after_clear() {
    let (dir, db_path, store) =
        open_test_session_store("interactive-1", "Interactive session", &[]);
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("one"), text_turn("two"), text_turn("fresh")])
            .build()
            .with_session(Arc::clone(&store), "interactive-1"),
    );

    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("interactive-1");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "first");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut next_lines = [&["second"][..], &["/clear", "new prompt"], &["/quit"]].into_iter();
    let mut host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            agent.try_lock().expect("agent unlocked").run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let lines = next_lines.next().expect("expected turn");
            let tx = tx.clone();
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted)
                    .await
                    .expect("persist turn");
                for line in lines {
                    send_input_line(&tx, line);
                }
                Ok(())
            })
        })),
        ..TestHost::default()
    };
    wire_agent_session_host(&mut host, &agent, Arc::clone(&store));

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should exit cleanly");

    let fresh_id = app.session_id().expect("fresh session").to_owned();
    drop(agent);
    drop(app);
    drop(store);

    let reopened = SessionStore::open(&db_path).expect("reopen session store");
    assert_eq!(
        reopened
            .load_active_messages("interactive-1")
            .expect("reload original session"),
        [
            Message::user("first"),
            Message::assistant("one"),
            Message::user("second"),
            Message::assistant("two"),
        ]
    );
    assert_eq!(
        reopened
            .load_active_messages(&fresh_id)
            .expect("reload fresh session"),
        [Message::user("new prompt"), Message::assistant("fresh")]
    );
}

#[tokio::test]
async fn failed_clear_preserves_session_and_transcript() {
    let (dir, _db_path, store) = open_test_session_store("original", "Original", &[]);
    let agent = RefCell::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("reply")])
            .build()
            .with_session(Arc::clone(&store), "original"),
    );
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("original");
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "first");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut attempts = 0usize;
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            agent.borrow().run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        persist_turn_messages: Box::new(|_, _, _| {
            attempts += 1;
            if attempts == 1 {
                send_input_line(&tx, "/clear");
            } else {
                send_input_line(&tx, "/quit");
            }
            Err("sqlite locked".into())
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should handle failed clear");

    assert_eq!(app.session_id(), Some("original"));
    assert_eq!(
        app.messages(),
        [Message::user("first"), Message::assistant("reply")]
    );
    let notice = app.notices().primary().expect("clear error");
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert_eq!(
        notice.message,
        "Failed to persist session before clearing: sqlite locked"
    );
    let remaining: Vec<String> = store
        .lock()
        .expect("lock store")
        .list_sessions(SessionArchiveFilter::All)
        .expect("list sessions")
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(
        remaining,
        vec!["original"],
        "failed /clear must not create an extra session row"
    );
}

#[tokio::test]
async fn startup_resume_from_unpersisted_draft_creates_no_empty_session() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let saved = vec![Message::user("earlier"), Message::assistant("saved reply")];
    let (mut app, store) =
        test_app_with_sessions([SessionSeed::new("existing-1").messages(saved.clone())]);
    let agent = AsyncMutex::new(AgentTestBuilder::new(dir.path()).build());
    assert_eq!(app.session_id(), None);
    assert!(
        agent
            .try_lock()
            .expect("agent unlocked")
            .session()
            .is_none()
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "/resume existing-1");
    send_input_line(&tx, "/quit");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let store_for_switch = Arc::clone(&store);
    let host = TestHost::<TestBackend> {
        switch_session_async: Some(Box::new(|id| {
            let store = Arc::clone(&store_for_switch);
            let agent = &agent;
            Box::pin(async move {
                let mut guard = agent.lock().await;
                switch_agent_session(&mut guard, Some(&store), &id).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should resume existing session");

    assert_eq!(app.session_id(), Some("existing-1"));
    assert_eq!(
        agent
            .try_lock()
            .expect("agent unlocked")
            .session()
            .map(|(_, id)| id.to_owned()),
        Some("existing-1".to_owned())
    );
    assert_eq!(app.messages(), saved.as_slice());
    let ids: Vec<String> = store
        .lock()
        .expect("lock store")
        .list_sessions(SessionArchiveFilter::All)
        .expect("list sessions")
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(
        ids,
        vec!["existing-1"],
        "resuming from a fresh startup session must not leave an empty session row"
    );
}

#[tokio::test]
async fn clear_then_quit_without_submitting_creates_no_new_session_row() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let saved = vec![Message::user("first"), Message::assistant("reply")];
    let (app, store) =
        test_app_with_sessions([SessionSeed::new("original").messages(saved.clone())]);
    let mut app = app.with_session_id("original").with_messages(saved);
    app.set_context_metadata(ox_core::context::AgentContextMetadata {
        deferred_tools_loaded: 1,
        ..Default::default()
    });
    let agent = RefCell::new(
        AgentTestBuilder::new(dir.path())
            .build()
            .with_session(Arc::clone(&store), "original"),
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "/clear");
    send_input_line(&tx, "/quit");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let host = TestHost::<TestBackend> {
        detach_session: Box::new(|| {
            agent.borrow_mut().clear_session();
        }),
        on_sync_context_metadata: Box::new(|app| {
            super::super::sync_agent_context_metadata(&agent.borrow(), app);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should exit cleanly after /clear");

    assert_eq!(app.session_id(), None);
    assert_eq!(app.session_context_snapshot().deferred_tools_loaded, 0);
    assert!(agent.borrow().session().is_none());
    assert_eq!(app.messages(), []);
    let ids: Vec<String> = store
        .lock()
        .expect("lock store")
        .list_sessions(SessionArchiveFilter::All)
        .expect("list sessions")
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(
        ids,
        vec!["original"],
        "/clear followed by /quit without submitting must not create an empty session row"
    );
}

#[tokio::test]
async fn clear_preserves_history_and_the_prompt_queued_during_plugin_loading() {
    let messages = vec![Message::user("first"), Message::assistant("reply")];
    let mut app = test_app().with_messages(messages.clone());
    app.begin_plugin_load(PluginLoadKind::Startup);
    app.queue_pending_submit(
        vec![ox_core::message::ContentBlock::Text {
            text: "follow up".into(),
        }],
        Vec::new(),
        None,
    );
    app.set_input("/clear".into());
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);

    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("handle clear");

    assert_eq!(app.messages(), messages);
    assert_eq!(
        app.finish_plugin_load().expect("queued prompt").content,
        vec![ox_core::message::ContentBlock::Text {
            text: "follow up".into(),
        }]
    );
    let notice = app.notices().primary().expect("clear warning");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert!(notice.message.contains("a prompt is queued"));
}

#[tokio::test]
async fn done_after_mid_turn_compaction_persists_only_the_new_reply() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let mut app = test_app().with_messages(vec![
        Message::user("first"),
        Message::assistant("one"),
        Message::user("second"),
        Message::assistant("two"),
    ]);
    let mut turn_persistence = TurnPersistence::new(app.messages().len());
    let history = app.submit_user_message("latest".into(), Vec::new());
    let summary = "Earlier turns";
    let store = SessionSeed::new("s-compact")
        .messages(history)
        .compaction(3, summary, "auto")
        .into_shared_store();
    let summary_msg = store
        .lock()
        .expect("lock store")
        .latest_compaction("s-compact")
        .expect("load compaction")
        .expect("compaction recorded")
        .to_summary_message();
    let agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_session(Arc::clone(&store), "s-compact");
    let mut active_turn = ActiveTurn::default();
    let mut host = TestHost::<TestBackend> {
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let agent = &agent;
            Box::pin(async move {
                persist_agent_turn_messages(agent, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };
    let mut messages = vec![summary_msg, Message::user("latest")];
    let compacted = AgentEvent::Compacted {
        before_messages: app.messages().len(),
        after_messages: messages.len(),
        summary_chars: summary.len(),
        trigger: CompactionTrigger::Auto,
        messages: messages.clone(),
    };
    messages.push(Message::assistant("answer"));

    for event in [compacted, done(messages.clone())] {
        handle_agent_event(
            Some(event),
            &mut app,
            &mut turn_persistence,
            &mut active_turn,
            &mut host,
        )
        .await;
    }

    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages("s-compact")
            .expect("load compacted session"),
        messages
    );
}

#[tokio::test]
async fn failed_persistence_retries_the_unsaved_suffix_on_the_next_turn() {
    let saved = [Message::user("saved"), Message::assistant("ok")];
    let (dir, db_path, store) = open_test_session_store("s-retry", "Retry test", &saved);
    let agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_session(Arc::clone(&store), "s-retry");
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-retry")
        .with_messages(saved.to_vec());
    let mut turn_persistence = TurnPersistence::new(app.messages().len());
    let mut active_turn = ActiveTurn::default();
    let mut failed_once = false;
    let mut host = TestHost::<TestBackend> {
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            if !failed_once {
                failed_once = true;
                return Box::pin(std::future::ready(Err("sqlite locked".into())));
            }
            let agent = &agent;
            Box::pin(async move {
                persist_agent_turn_messages(agent, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    let mut first_messages = app.submit_user_message("first".into(), Vec::new());
    first_messages.push(Message::assistant("one"));
    handle_agent_event(
        Some(done(first_messages)),
        &mut app,
        &mut turn_persistence,
        &mut active_turn,
        &mut host,
    )
    .await;
    assert!(
        app.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::System(msg) if msg == "failed to persist session: sqlite locked"
        )),
        "first failed save should surface a system error"
    );

    let mut second_messages = app.submit_user_message("second".into(), Vec::new());
    second_messages.push(Message::assistant("two"));
    handle_agent_event(
        Some(done(second_messages)),
        &mut app,
        &mut turn_persistence,
        &mut active_turn,
        &mut host,
    )
    .await;
    drop(host);
    drop(agent);
    drop(app);
    drop(store);

    let reopened = SessionStore::open(&db_path).expect("reopen session store");
    assert_eq!(
        reopened
            .load_active_messages("s-retry")
            .expect("reload active messages"),
        [
            Message::user("saved"),
            Message::assistant("ok"),
            Message::user("first"),
            Message::assistant("one"),
            Message::user("second"),
            Message::assistant("two"),
        ]
    );
}

#[tokio::test]
async fn clear_retries_unsaved_completed_turn_and_preserves_transcript_on_failure() {
    let (dir, db_path, store) = open_test_session_store("s-unsaved", "Unsaved session", &[]);
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("important reply")])
            .build()
            .with_session(Arc::clone(&store), "s-unsaved"),
    );
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-unsaved");
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "important question");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut persist_attempts = 0usize;
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            agent.try_lock().expect("agent unlocked").run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            persist_attempts += 1;
            if persist_attempts <= 2 {
                if persist_attempts == 1 {
                    send_input_line(&tx, "/clear");
                } else {
                    send_input_line(&tx, "/clear");
                    send_input_line(&tx, "/quit");
                }
                return Box::pin(std::future::ready(Err("disk full".into())));
            }
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should exit cleanly");

    assert_eq!(
        app.session_id(),
        None,
        "second /clear should detach the session once persistence succeeds"
    );
    assert_eq!(app.messages(), []);
    drop(agent);
    drop(app);
    drop(store);

    let reopened = SessionStore::open(&db_path).expect("reopen session store");
    assert_eq!(
        reopened
            .load_active_messages("s-unsaved")
            .expect("reload previous session"),
        [
            Message::user("important question"),
            Message::assistant("important reply"),
        ]
    );
}

#[tokio::test]
async fn steer_then_error_reconciles_history_and_persists_next_turn() {
    let (dir, db_path, store) = open_test_session_store("s-steer", "Steer test", &[]);
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([
                tool_call_turn("call_1", "missing_tool", serde_json::json!({})),
                error_turn(ClientError::StreamParse("upstream dropped".into())),
                text_turn("recovered reply"),
            ])
            .build()
            .with_session(Arc::clone(&store), "s-steer"),
    );
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-steer");
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "first prompt");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut turn_count = 0usize;
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            turn_count += 1;
            if turn_count == 1 {
                let (steer_tx, steer_rx) = steering_channel();
                steer_tx
                    .send("mid-turn steer", SteeringMode::Queue)
                    .expect("queue steering");
                drop(steering);
                let stream = agent.try_lock().expect("agent unlocked").run(
                    messages,
                    RunOptions::default()
                        .with_steering(steer_rx)
                        .with_cancel(cancel),
                );
                let tx_next = tx.clone();
                Box::pin(stream.inspect(move |event| {
                    if matches!(event, AgentEvent::Error(_)) {
                        send_input_line(&tx_next, "follow up");
                    }
                }))
            } else {
                agent.try_lock().expect("agent unlocked").run(
                    messages,
                    RunOptions::default()
                        .with_steering(steering)
                        .with_cancel(cancel),
                )
            }
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let tx = tx.clone();
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await?;
                send_input_line(&tx, "/quit");
                Ok(())
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should exit cleanly");

    drop(agent);
    drop(app);
    drop(store);

    let reopened = SessionStore::open(&db_path).expect("reopen session store");
    let persisted = reopened
        .load_active_messages("s-steer")
        .expect("reload steered session");
    let tail = &persisted[persisted.len().saturating_sub(3)..];
    assert_eq!(
        tail,
        [
            Message::user("mid-turn steer"),
            Message::user("follow up"),
            Message::assistant("recovered reply"),
        ]
    );
}

#[derive(Clone, Copy)]
enum SessionTransitionCase {
    Rewind,
    Archive,
    ResumeShorter,
    ForkAtTurn,
    Compact,
}

#[tokio::test]
async fn run_loop_persists_next_turn_after_session_transitions() {
    let cases = [
        ("rewind", SessionTransitionCase::Rewind),
        ("archive", SessionTransitionCase::Archive),
        ("resume_shorter", SessionTransitionCase::ResumeShorter),
        ("fork_at_turn", SessionTransitionCase::ForkAtTurn),
        ("compaction", SessionTransitionCase::Compact),
    ];

    for (label, transition) in cases {
        Box::pin(assert_next_turn_persists_after_transition(
            label, transition,
        ))
        .await;
    }
}

async fn assert_next_turn_persists_after_transition(
    label: &str,
    transition: SessionTransitionCase,
) {
    let initial_messages = vec![
        Message::user("turn 1"),
        Message::assistant("reply 1"),
        Message::user("turn 2"),
        Message::assistant("reply 2"),
    ];
    let (dir, db_path, store) = seed_transition_store(transition, &initial_messages);
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("after transition")])
            .build()
            .with_session(Arc::clone(&store), "s-main"),
    );
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-main")
        .with_messages(initial_messages);
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    queue_transition_commands(&tx, transition);
    send_input_line(&tx, "after prompt");

    let store_for_compact = Arc::clone(&store);
    let store_for_fork = Arc::clone(&store);
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            agent.try_lock().expect("agent unlocked").run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let tx = tx.clone();
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await?;
                send_input_line(&tx, "/quit");
                Ok(())
            })
        })),
        on_rewind_async: Some(Box::new(|turn_index| {
            let agent = &agent;
            Box::pin(async move {
                let mut guard = agent.lock().await;
                rewind_agent_session(&mut guard, turn_index).await
            })
        })),
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_for_fork, source_id.unwrap_or("s-main"), at, title)
        }),
        start_compact: Box::new(move |messages, trigger, _, _| {
            matches!(transition, SessionTransitionCase::Compact).then(|| {
                let prepared = compact_main_session_for_test(&store_for_compact, messages, trigger);
                Box::pin(async move { Some(Ok(prepared)) }) as _
            })
        }),
        ..TestHost::default()
    };
    wire_agent_session_host(&mut host, &agent, Arc::clone(&store));

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .unwrap_or_else(|_| panic!("case `{label}` timed out"))
    .unwrap_or_else(|err| panic!("case `{label}` failed: {err}"));

    let active_session_id = app
        .session_id()
        .unwrap_or_else(|| panic!("case `{label}` missing session id"))
        .to_owned();
    drop(agent);
    drop(app);
    drop(store);

    let reopened = SessionStore::open(&db_path).expect("reopen session store");
    let persisted = reopened
        .load_active_messages(&active_session_id)
        .unwrap_or_else(|err| panic!("case `{label}` reload failed: {err}"));
    assert_transition_persisted_history(label, transition, &active_session_id, &persisted);
}

fn assert_transition_persisted_history(
    label: &str,
    transition: SessionTransitionCase,
    active_session_id: &str,
    persisted: &[Message],
) {
    let expected_messages = match transition {
        SessionTransitionCase::Rewind => {
            assert_eq!(active_session_id, "s-main", "case `{label}` session id");
            vec![
                Message::user("turn 1"),
                Message::assistant("reply 1"),
                Message::user("after prompt"),
                Message::assistant("after transition"),
            ]
        }
        SessionTransitionCase::Archive => {
            assert_ne!(active_session_id, "s-main", "case `{label}` session id");
            vec![
                Message::user("after prompt"),
                Message::assistant("after transition"),
            ]
        }
        SessionTransitionCase::ResumeShorter => {
            assert_eq!(active_session_id, "s-short", "case `{label}` session id");
            vec![
                Message::user("short prompt"),
                Message::assistant("short reply"),
                Message::user("after prompt"),
                Message::assistant("after transition"),
            ]
        }
        SessionTransitionCase::ForkAtTurn => {
            assert_ne!(active_session_id, "s-main", "case `{label}` session id");
            vec![
                Message::user("turn 1"),
                Message::user("after prompt"),
                Message::assistant("after transition"),
            ]
        }
        SessionTransitionCase::Compact => {
            assert_eq!(active_session_id, "s-main", "case `{label}` session id");
            let meta = CompactionMetadata {
                summary: "Compacted earlier turns".into(),
                ..CompactionMetadata::default()
            };
            vec![
                Message::user(ox_core::compaction::render_compaction_summary(&meta))
                    .with_compaction(meta),
                Message::user("after prompt"),
                Message::assistant("after transition"),
            ]
        }
    };
    assert_eq!(
        persisted, expected_messages,
        "case `{label}` must persist the expected active history after transition"
    );
}

fn seed_transition_store(
    transition: SessionTransitionCase,
    initial_messages: &[Message],
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Arc<std::sync::Mutex<SessionStore>>,
) {
    let (dir, db_path, store) = open_test_session_store("s-main", "Main session", initial_messages);
    if matches!(transition, SessionTransitionCase::ResumeShorter) {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                "s-short",
                "Short session",
                ox_core::test_support::TEST_MODEL,
                dir.path().to_str().expect("utf8 path"),
            )
            .expect("create short session");
        guard
            .append_message("s-short", &Message::user("short prompt"))
            .expect("append short prompt");
        guard
            .append_message("s-short", &Message::assistant("short reply"))
            .expect("append short reply");
    }
    (dir, db_path, store)
}

fn queue_transition_commands(
    tx: &tokio::sync::mpsc::UnboundedSender<io::Result<Event>>,
    transition: SessionTransitionCase,
) {
    match transition {
        SessionTransitionCase::Rewind => {
            send_input_line(tx, "/rewind --no-prefill");
            tx.send(Ok(Event::Key(key(KeyCode::Enter))))
                .expect("confirm rewind");
        }
        SessionTransitionCase::Archive => send_input_line(tx, "/archive"),
        SessionTransitionCase::ResumeShorter => send_input_line(tx, "/resume s-short"),
        SessionTransitionCase::ForkAtTurn => send_input_line(tx, "/fork 1"),
        SessionTransitionCase::Compact => send_input_line(tx, "/compact"),
    }
}

fn compact_main_session_for_test(
    store: &Arc<std::sync::Mutex<SessionStore>>,
    messages: Vec<Message>,
    trigger: CompactionTrigger,
) -> CompactPrepared {
    let record = store
        .lock()
        .expect("lock store")
        .record_compaction("s-main", 3, "Compacted earlier turns", trigger.as_str())
        .expect("record compaction");
    let metadata = record.metadata();
    let rendered = ox_core::compaction::render_compaction_summary(&metadata);
    let next_messages = vec![record.to_summary_message()];
    let outcome = CompactionOutcome {
        before_messages: messages.len(),
        after_messages: next_messages.len(),
        summary: rendered,
        metadata,
        trigger,
        compacted_prefix_len: 4,
        preserved_context_tags: Vec::new(),
    };
    CompactPrepared::Mock {
        original_messages: messages,
        next_messages,
        outcome: Box::new(outcome),
    }
}

fn open_test_session_store(
    session_id: &str,
    title: &str,
    messages: &[Message],
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Arc<std::sync::Mutex<SessionStore>>,
) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                session_id,
                title,
                ox_core::test_support::TEST_MODEL,
                dir.path().to_str().expect("utf8 path"),
            )
            .expect("create session");
        for msg in messages {
            guard
                .append_message(session_id, msg)
                .expect("append initial message");
        }
    }
    (dir, db_path, store)
}

fn send_input_line(tx: &tokio::sync::mpsc::UnboundedSender<io::Result<Event>>, line: &str) {
    for ch in line.chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");
}

fn wire_agent_session_host<'a>(
    host: &mut TestHost<'a, TestBackend>,
    agent: &'a AsyncMutex<ox_core::agent::Agent>,
    store: Arc<std::sync::Mutex<SessionStore>>,
) {
    let store_for_ensure = Arc::clone(&store);
    host.ensure_session_async = Some(Box::new(move |title, model, working_dir| {
        let store = Arc::clone(&store_for_ensure);
        Box::pin(async move {
            let mut guard = agent.lock().await;
            ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
        })
    }));
    host.detach_session = Box::new(|| {
        agent.try_lock().expect("agent unlocked").clear_session();
    });
    host.switch_session_async = Some(Box::new(move |id| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let mut guard = agent.lock().await;
            switch_agent_session(&mut guard, Some(&store), &id).await
        })
    }));
}

fn test_agent_host(
    dir: &std::path::Path,
    session_store: Option<Arc<std::sync::Mutex<SessionStore>>>,
) -> AgentHost {
    AgentHost {
        agent: AgentTestBuilder::new(dir).build(),
        session_store,
        model_resolver: None,
        last_synced_catalog_gen: 0,
        plugin_reloader: None,
        doctor_runner: None,
        cwd: dir.to_path_buf(),
        keyboard_enhancement: false,
    }
}

#[tokio::test]
async fn session_notices_use_configured_command_prefix() {
    let mut cfg = TuiConfig::default();
    cfg.input.triggers.command = ':';

    let (app, _store) = test_app_with_sessions([
        SessionSeed::new("s-main").messages([Message::user("hello")]),
        SessionSeed::new("s-side").messages([Message::user("side")]),
    ]);
    let mut app = app
        .with_tui_config(cfg)
        .with_session_id("s-main")
        .with_messages(vec![Message::user("hello")]);
    app.open_side_chat(Some("s-side".into()), "Side".into(), vec![], 0);
    app.unfocus_side_chat();
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    app.set_input(":resume s-side".into());
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut stream::pending(),
        TestHost::<TestBackend>::default(),
    )
    .await
    .expect("run_loop should warn about active side chat");
    let side_notice = app
        .notices()
        .get("session.resume")
        .expect("side chat warning");
    assert_eq!(
        side_notice.message,
        "Close the side chat with :side close before resuming this session."
    );

    app.set_input(":clear".into());
    let mut clear_events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    run_loop(
        &mut terminal,
        &mut app,
        &mut clear_events,
        &mut stream::pending(),
        TestHost::<TestBackend>::default(),
    )
    .await
    .expect("run_loop should clear session with custom prefix");
    let clear_notice = app.notices().get("session.clear").expect("clear notice");
    assert_eq!(
        clear_notice.message,
        "Started a new session. Use :resume to reopen the previous session."
    );
}

#[tokio::test]
async fn ephemeral_clear_resets_session_state_and_syncs_context_metadata() {
    let mut app = test_app().with_messages(vec![Message::user("ephemeral turn")]);
    assert!(app.session_store().is_none());
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let reset_calls = Arc::new(AtomicUsize::new(0));
    let reset_calls_hook = Arc::clone(&reset_calls);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);
    let detach_calls = Arc::new(AtomicUsize::new(0));
    let detach_calls_hook = Arc::clone(&detach_calls);
    let host = TestHost::<TestBackend> {
        on_reset_session_state: Box::new(move || {
            reset_calls_hook.fetch_add(1, Ordering::SeqCst);
        }),
        on_sync_context_metadata: Box::new(move |_| {
            sync_calls_hook.fetch_add(1, Ordering::SeqCst);
        }),
        detach_session: Box::new(move || {
            detach_calls_hook.fetch_add(1, Ordering::SeqCst);
        }),
        ..TestHost::default()
    };

    app.set_input("/clear".into());
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut stream::pending(),
        host,
    )
    .await
    .expect("run_loop should clear ephemeral session");

    assert_eq!(app.messages(), []);
    assert_eq!(reset_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
    assert_eq!(detach_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn agent_host_deferred_session_lifecycle_and_fork_behaviors() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let model = ox_core::test_support::TEST_MODEL;
    assert_ephemeral_agent_host_behaviors(dir.path()).await;

    let saved = vec![Message::user("hello"), Message::assistant("hi")];
    let store = SessionSeed::new("existing-1")
        .title("Existing")
        .messages(saved.clone())
        .into_shared_store();
    let mut host = test_agent_host(dir.path(), Some(Arc::clone(&store)));

    let err = host
        .fork_session(None, ForkPoint::Head, None, false)
        .await
        .expect_err("forking unpersisted draft should fail");
    assert_eq!(err.to_string(), "nothing to fork yet, send a message first");

    let forked = host
        .fork_session(Some("existing-1"), ForkPoint::Head, Some("Side"), false)
        .await
        .expect("forking existing session from draft should succeed")
        .expect("forked session record");
    assert_eq!(forked.messages, saved);
    assert!(host.agent.session().is_none());

    let side_run = host
        .start_side_turn(
            forked.messages.clone(),
            "side follow-up".into(),
            Some(forked.record.id.clone()),
            CancellationToken::new(),
        )
        .await
        .expect("start_side_turn from unpersisted draft should attach session_store");
    assert_eq!(
        side_run.session_id.as_deref(),
        Some(forked.record.id.as_str())
    );
    let mut side_msgs = forked.messages.clone();
    side_msgs.extend([
        Message::user("side follow-up"),
        Message::assistant("side reply"),
    ]);
    host.persist_side_messages(
        Some(&forked.record.id),
        &side_msgs,
        forked.messages.len(),
        false,
    )
    .await
    .expect("persist_side_messages from unpersisted draft should succeed");
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages(&forked.record.id)
            .expect("load persisted side chat"),
        side_msgs
    );

    let (switched_msgs, has_summary) = host
        .switch_session("existing-1")
        .await
        .expect("switching from draft to existing session should succeed");
    assert_eq!((switched_msgs, has_summary), (saved, false));
    assert_eq!(host.agent.session().map(|(_, id)| id), Some("existing-1"));

    host.detach_session();
    assert!(host.agent.session().is_none());

    let created_id = host
        .ensure_session("Untitled", model, "/work")
        .await
        .expect("ensure_session should create row")
        .expect("created session id");
    assert_eq!(
        host.agent.session().map(|(_, id)| id),
        Some(created_id.as_str())
    );
    let idempotent_id = host
        .ensure_session("Ignored", model, "/work")
        .await
        .expect("ensure_session should be idempotent")
        .expect("existing session id");
    assert_eq!(idempotent_id, created_id);
}

async fn assert_ephemeral_agent_host_behaviors(dir: &std::path::Path) {
    let mut ephemeral = test_agent_host(dir, None);
    let model = ox_core::test_support::TEST_MODEL;
    assert_eq!(
        ephemeral.ensure_session("Untitled", model, "/work").await,
        Ok(None)
    );
    assert!(ephemeral.agent.session().is_none());
    assert!(
        ephemeral
            .fork_session(None, ForkPoint::Head, None, false)
            .await
            .expect("ephemeral fork_session")
            .is_none()
    );
    let ephemeral_side = ephemeral
        .start_side_turn(Vec::new(), "side q".into(), None, CancellationToken::new())
        .await
        .expect("ephemeral start_side_turn");
    assert_eq!(ephemeral_side.session_id, None);
    let side_pair = [Message::user("side q"), Message::assistant("side a")];
    ephemeral
        .persist_side_messages(None, &side_pair, 0, false)
        .await
        .expect("ephemeral persist_side_messages");
}

#[tokio::test]
async fn transient_ensure_session_failure_recovers_full_history_on_next_turn() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("reply 1"), text_turn("reply 2")])
            .build(),
    );
    let mut app = test_app().with_session_store(Arc::clone(&store));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "first");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut ensure_attempts = 0usize;
    let mut start_attempts = 0usize;
    let persist_calls = Arc::new(AtomicUsize::new(0));
    let persist_calls_cb = Arc::clone(&persist_calls);
    let tx_after_first = tx.clone();
    let store_for_ensure = Arc::clone(&store);
    let agent_ref = &agent;
    let host = TestHost::<TestBackend> {
        ensure_session_async: Some(Box::new(move |title, model, working_dir| {
            ensure_attempts += 1;
            if ensure_attempts == 1 {
                return Box::pin(std::future::ready(Err("sqlite busy".into())));
            }
            let store = Arc::clone(&store_for_ensure);
            Box::pin(async move {
                let mut guard = agent_ref.lock().await;
                ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
            })
        })),
        start_turn: Box::new(|messages, steering, cancel| {
            start_attempts += 1;
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let stream = agent
                .try_lock()
                .expect("agent unlocked")
                .run(messages, opts);
            if start_attempts == 1 {
                let tx_next = tx_after_first.clone();
                Box::pin(stream.inspect(move |event| {
                    if matches!(event, AgentEvent::Done { .. }) {
                        send_input_line(&tx_next, "second");
                    }
                }))
            } else {
                stream
            }
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            persist_calls_cb.fetch_add(1, Ordering::Relaxed);
            let tx = tx.clone();
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await?;
                send_input_line(&tx, "/quit");
                Ok(())
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should recover on turn 2");

    assert_eq!(persist_calls.load(Ordering::Relaxed), 1);
    assert!(
        app.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::System(s) if s == "failed to create session: sqlite busy"
        )),
        "expected lowercase session creation error"
    );
    let session_id = app.session_id().expect("turn 2 created session").to_owned();
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_active_messages(&session_id)
            .expect("load recovered session"),
        [
            Message::user("first"),
            Message::assistant("reply 1"),
            Message::user("second"),
            Message::assistant("reply 2"),
        ]
    );
}

#[tokio::test]
async fn side_list_on_unpersisted_draft_reports_no_side_chats() {
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let mut app = test_app().with_session_store(store);
    assert_eq!(app.session_id(), None);
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "/side list");
    send_input_line(&tx, "/quit");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend>::default(),
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should handle /side list");

    let system_msgs: Vec<&str> = app
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        system_msgs.contains(&"No side chats for this session."),
        "expected empty side chat message, got: {system_msgs:?}"
    );
}

#[tokio::test]
async fn clear_after_transient_ensure_session_failure_persists_turn_before_clearing() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("saved reply")])
            .build(),
    );
    let mut app = test_app().with_session_store(Arc::clone(&store));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "important draft");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut ensure_attempts = 0usize;
    let tx_after_first = tx.clone();
    let store_for_ensure = Arc::clone(&store);
    let agent_ref = &agent;
    let host = TestHost::<TestBackend> {
        ensure_session_async: Some(Box::new(move |title, model, working_dir| {
            ensure_attempts += 1;
            if ensure_attempts == 1 {
                return Box::pin(std::future::ready(Err("sqlite busy".into())));
            }
            let store = Arc::clone(&store_for_ensure);
            Box::pin(async move {
                let mut guard = agent_ref.lock().await;
                ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
            })
        })),
        detach_session: Box::new(|| {
            agent.try_lock().expect("agent unlocked").clear_session();
        }),
        start_turn: Box::new(|messages, steering, cancel| {
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx_after_first.clone();
            Box::pin(
                agent
                    .try_lock()
                    .expect("agent unlocked")
                    .run(messages, opts)
                    .inspect(move |event| {
                        if matches!(event, AgentEvent::Done { .. }) {
                            send_input_line(&tx_next, "/clear");
                            send_input_line(&tx_next, "/quit");
                        }
                    }),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should persist turn 1 before clearing");

    assert_eq!(app.session_id(), None);
    assert!(
        agent
            .try_lock()
            .expect("agent unlocked")
            .session()
            .is_none()
    );
    assert_eq!(app.messages(), []);
    let guard = store.lock().expect("lock store");
    let sessions = guard
        .list_sessions(SessionArchiveFilter::All)
        .expect("list sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title, "important draft");
    assert_eq!(
        guard
            .load_active_messages(&sessions[0].id)
            .expect("load saved session"),
        [
            Message::user("important draft"),
            Message::assistant("saved reply"),
        ]
    );
}

#[tokio::test]
async fn clear_after_persistent_ensure_session_failure_preserves_transcript_and_ok_none_clears() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = RefCell::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("unsaved reply")])
            .build(),
    );
    let mut app = test_app().with_session_store(Arc::clone(&store));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "keep this");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let tx_done = tx.clone();
    let host = TestHost::<TestBackend> {
        ensure_session: Box::new(|_, _, _| Err("sqlite busy".into())),
        start_turn: Box::new(|messages, steering, cancel| {
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx_done.clone();
            Box::pin(agent.borrow().run(messages, opts).inspect(move |event| {
                if matches!(event, AgentEvent::Done { .. }) {
                    send_input_line(&tx_next, "/clear");
                    send_input_line(&tx_next, "/quit");
                }
            }))
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should handle persistent ensure_session error");

    assert_eq!(app.session_id(), None);
    assert_eq!(
        app.messages(),
        [
            Message::user("keep this"),
            Message::assistant("unsaved reply"),
        ]
    );
    let notice = app.notices().primary().expect("clear error notice");
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert_eq!(
        notice.message,
        "Failed to persist session before clearing: sqlite busy"
    );

    let agent_none = RefCell::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("ephemeral reply")])
            .build(),
    );
    let mut app_none = test_app().with_session_store(store);
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx2, "hello");
    let mut events2 = stream::poll_fn(move |cx| rx2.poll_recv(cx));
    let mut signals2 = stream::pending();
    let tx2_done = tx2.clone();
    let host_none = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx2_done.clone();
            Box::pin(
                agent_none
                    .borrow()
                    .run(messages, opts)
                    .inspect(move |event| {
                        if matches!(event, AgentEvent::Done { .. }) {
                            send_input_line(&tx_next, "/clear");
                            send_input_line(&tx_next, "/quit");
                        }
                    }),
            )
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app_none,
            &mut events2,
            &mut signals2,
            host_none,
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should clear when ensure_session returns Ok(None)");
    assert_eq!(app_none.messages(), []);
}

#[tokio::test]
async fn compaction_after_failed_ensure_session_does_not_advance_turn_persistence() {
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let initial = vec![
        Message::user("first"),
        Message::assistant("reply 1"),
        Message::user("second"),
        Message::assistant("reply 2"),
    ];
    let summary_meta = CompactionMetadata {
        summary: "summary".into(),
        ..CompactionMetadata::default()
    };
    let compacted_msgs = vec![
        Message::user("<compaction-summary>summary</compaction-summary>")
            .with_compaction(summary_meta.clone()),
        Message::assistant("ok"),
    ];
    let outcome_meta = CompactionOutcome {
        trigger: CompactionTrigger::Manual,
        before_messages: initial.len(),
        after_messages: compacted_msgs.len(),
        summary: "<compaction-summary>summary</compaction-summary>".into(),
        metadata: summary_meta,
        compacted_prefix_len: 2,
        preserved_context_tags: Vec::new(),
    };

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_messages(initial.clone());
    assert_eq!(app.session_id(), None);
    let mut active_turn = ActiveTurn::default();
    let mut turn_persistence = TurnPersistence::new(0);
    let mut host = TestHost::<TestBackend>::default();
    _ = handle_agent_event(
        Some(AgentEvent::Compacted {
            before_messages: initial.len(),
            after_messages: compacted_msgs.len(),
            summary_chars: outcome_meta.summary.len(),
            trigger: CompactionTrigger::Auto,
            messages: compacted_msgs.clone(),
        }),
        &mut app,
        &mut turn_persistence,
        &mut active_turn,
        &mut host,
    )
    .await;
    assert_eq!(
        turn_persistence.prefix_len(),
        0,
        "AgentEvent::Compacted on an unpersisted draft must not advance prefix_len"
    );

    for manual in [true, false] {
        let mut app = test_app()
            .with_session_store(Arc::clone(&store))
            .with_messages(initial.clone());
        let mut state = super::super::LoopState::new((80, 16), &mut app, &host);
        state.turn_persistence.reset(0);
        let (generation, _) = if manual {
            app.begin_manual_compaction();
            state.active_manual_compact.start()
        } else {
            state.active_idle_compact.start()
        };
        let prepared = CompactPrepared::Mock {
            original_messages: initial.clone(),
            next_messages: compacted_msgs.clone(),
            outcome: Box::new(outcome_meta.clone()),
        };
        super::super::actions::apply_compact_outcome(
            &mut app,
            CompactOutcome {
                generation,
                manual,
                result: Ok(prepared),
            },
            &mut state,
            &mut host,
        )
        .await;
        assert_eq!(
            state.turn_persistence.prefix_len(),
            0,
            "apply_compact_outcome(manual={manual}) on an unpersisted draft must not advance prefix_len"
        );
    }
}

fn done(messages: Vec<Message>) -> AgentEvent {
    AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    }
}

#[tokio::test]
async fn literal_compaction_summary_in_first_user_prompt_preserves_rewind_numbering_and_sqlite_parity()
 {
    for (session_id, first_prompt) in [
        ("s-exact", "<compaction-summary>x</compaction-summary>"),
        (
            "s-prose",
            "Explain <compaction-summary>x</compaction-summary> please",
        ),
    ] {
        let initial_messages = vec![
            Message::user(first_prompt),
            Message::assistant("first reply"),
            Message::user("second turn"),
            Message::assistant("second reply"),
        ];
        let (mut app, store) =
            test_app_with_sessions([SessionSeed::new(session_id).messages(initial_messages)]);

        assert!(
            super::super::handle_switch_session(&mut app, session_id, &mut |id| Ok(store
                .lock()
                .unwrap()
                .load_hydrated_active_history(id)?))
            .await
        );
        assert_eq!(
            app.entries()[0],
            TranscriptEntry::User(first_prompt.into()),
            "non-compacted session must render first user prompt as a user turn ({session_id})"
        );
        assert_eq!(app.session_context_snapshot().user_turns, 2);

        for ch in "/rewind".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

        let action = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            Some(AppAction::Rewind {
                turn_index: 1,
                prefill: true,
            }),
            "second turn must rewind as turn index 1 ({session_id})"
        );
        assert_eq!(app.apply_rewind(1, true).as_deref(), Some("second turn"));
        assert_eq!(
            app.messages(),
            &[
                Message::user(first_prompt),
                Message::assistant("first reply"),
            ],
            "TUI rewind must keep the first turn and remove only the second turn ({session_id})"
        );

        let deleted = store
            .lock()
            .unwrap()
            .rewind(
                session_id,
                ox_core::session::RewindTarget::BeforeActiveUserTurn(1),
            )
            .expect("rewind sqlite session");
        assert_eq!(deleted, 2, "SQLite rewind must delete only turn 1 + reply");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .load_active_messages(session_id)
                .unwrap(),
            vec![
                Message::user(first_prompt),
                Message::assistant("first reply"),
            ],
            "SQLite active messages must match TUI messages after rewind ({session_id})"
        );
    }
}

#[tokio::test]
async fn interactive_session_auto_titles_on_first_prompt_and_preserves_title_on_second_prompt() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("reply 1"), text_turn("reply 2")])
            .build(),
    );
    let mut app = test_app().with_session_store(Arc::clone(&store));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "  Fix   flaky session tests  ");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let mut turn_count = 0usize;
    let tx_turn = tx.clone();
    let store_for_ensure = Arc::clone(&store);
    let agent_ref = &agent;
    let host = TestHost::<TestBackend> {
        ensure_session_async: Some(Box::new(move |title, model, working_dir| {
            let store = Arc::clone(&store_for_ensure);
            Box::pin(async move {
                let mut guard = agent_ref.lock().await;
                ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
            })
        })),
        start_turn: Box::new(|messages, steering, cancel| {
            turn_count += 1;
            let current_turn = turn_count;
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx_turn.clone();
            Box::pin(
                agent
                    .try_lock()
                    .expect("agent unlocked")
                    .run(messages, opts)
                    .inspect(move |event| {
                        if matches!(event, AgentEvent::Done { .. }) {
                            if current_turn == 1 {
                                send_input_line(&tx_next, "Follow-up prompt should not rename");
                            } else {
                                send_input_line(&tx_next, "/quit");
                            }
                        }
                    }),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");

    let session_id = app.session_id().expect("session materialized");
    let record = store
        .lock()
        .expect("lock store")
        .get_session(session_id)
        .expect("get session")
        .expect("session record");
    assert_eq!(record.title, "Fix flaky session tests");
}

#[tokio::test]
async fn attachments_only_first_prompt_uses_untitled_then_follow_up_text_updates_title() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("saw image"), text_turn("explained")])
            .build(),
    );
    let mut app = test_app().with_session_store(Arc::clone(&store));
    app.load_composer_blocks(vec![ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("diagram.png".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    }]);
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("submit attachment-only prompt");
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let store_check = Arc::clone(&store);
    let mut turn_count = 0usize;
    let tx_turn = tx.clone();
    let store_for_ensure = Arc::clone(&store);
    let agent_ref = &agent;
    let host = TestHost::<TestBackend> {
        ensure_session_async: Some(Box::new(move |title, model, working_dir| {
            let store = Arc::clone(&store_for_ensure);
            Box::pin(async move {
                let mut guard = agent_ref.lock().await;
                ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
            })
        })),
        start_turn: Box::new(|messages, steering, cancel| {
            turn_count += 1;
            let current_turn = turn_count;
            if current_turn == 1 {
                let sessions = store_check
                    .lock()
                    .expect("lock store")
                    .list_sessions(SessionArchiveFilter::All)
                    .expect("list sessions");
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].title, DEFAULT_SESSION_TITLE);
            }
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx_turn.clone();
            Box::pin(
                agent
                    .try_lock()
                    .expect("agent unlocked")
                    .run(messages, opts)
                    .inspect(move |event| {
                        if matches!(event, AgentEvent::Done { .. }) {
                            if current_turn == 1 {
                                send_input_line(&tx_next, "Summarize this architecture diagram");
                            } else {
                                send_input_line(&tx_next, "/quit");
                            }
                        }
                    }),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");

    let session_id = app.session_id().expect("session materialized");
    let record = store
        .lock()
        .expect("lock store")
        .get_session(session_id)
        .expect("get session")
        .expect("session record");
    assert_eq!(record.title, "Summarize this architecture diagram");
}

#[tokio::test]
async fn resumed_placeholder_session_auto_titles_on_next_prompt() {
    for placeholder in [INTERACTIVE_PLACEHOLDER_TITLE, DEFAULT_SESSION_TITLE, ""] {
        let title = Box::pin(run_prompt_on_persisted_session_and_read_title(
            placeholder,
            None,
            "Audit SQLite lock handling",
        ))
        .await;
        assert_eq!(
            title, "Audit SQLite lock handling",
            "placeholder {placeholder:?} should auto-title"
        );
    }
}

#[tokio::test]
async fn manually_renamed_session_title_is_preserved_on_next_prompt() {
    let custom_title = Box::pin(run_prompt_on_persisted_session_and_read_title(
        "My custom title",
        None,
        "Do not overwrite custom title",
    ))
    .await;
    assert_eq!(custom_title, "My custom title");

    let renamed_title = Box::pin(run_prompt_on_persisted_session_and_read_title(
        INTERACTIVE_PLACEHOLDER_TITLE,
        Some("Manually renamed via /resume"),
        "Do not overwrite manual title",
    ))
    .await;
    assert_eq!(renamed_title, "Manually renamed via /resume");
}

async fn run_prompt_on_persisted_session_and_read_title(
    initial_title: &str,
    manual_rename: Option<&str>,
    prompt: &str,
) -> String {
    let dir = tempfile::tempdir().expect("create tempdir");
    let (app, store) = test_app_with_sessions([SessionSeed::new("s-title").title(initial_title)]);
    if let Some(renamed) = manual_rename {
        store
            .lock()
            .expect("lock store")
            .update_title("s-title", renamed)
            .expect("rename session");
    }
    let mut app = app.with_session_id("s-title");
    let agent = AsyncMutex::new(
        AgentTestBuilder::new(dir.path())
            .turns([text_turn("done")])
            .build()
            .with_session(Arc::clone(&store), "s-title"),
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, prompt);
    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let tx_done = tx.clone();
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(|messages, steering, cancel| {
            let opts = RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel);
            let tx_next = tx_done.clone();
            Box::pin(
                agent
                    .try_lock()
                    .expect("agent unlocked")
                    .run(messages, opts)
                    .inspect(move |event| {
                        if matches!(event, AgentEvent::Done { .. }) {
                            send_input_line(&tx_next, "/quit");
                        }
                    }),
            )
        }),
        persist_turn_messages_async: Some(Box::new(|messages, prefix_len, compacted| {
            let agent = &agent;
            Box::pin(async move {
                let guard = agent.lock().await;
                persist_agent_turn_messages(&guard, &messages, prefix_len, compacted).await
            })
        })),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");

    store
        .lock()
        .expect("lock store")
        .get_session("s-title")
        .expect("get session")
        .expect("session exists")
        .title
}

#[tokio::test]
async fn mailbox_turn_does_not_hijack_or_overwrite_session_title() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let agent = AsyncMutex::new(AgentTestBuilder::new(dir.path()).build());
    let mut app = test_app().with_session_store(Arc::clone(&store));
    let mut active_turn = ActiveTurn::default();
    let store_for_ensure = Arc::clone(&store);
    let agent_ref = &agent;
    let mut host = TestHost::<TestBackend> {
        ensure_session_async: Some(Box::new(move |title, model, working_dir| {
            let store = Arc::clone(&store_for_ensure);
            Box::pin(async move {
                let mut guard = agent_ref.lock().await;
                ensure_agent_session(&mut guard, Some(&store), &title, &model, &working_dir).await
            })
        })),
        start_turn: Box::new(|_, _, _| Box::pin(stream::pending())),
        ..TestHost::default()
    };
    let mail = PeerMessage {
        id: 1,
        from: "worker-1".into(),
        to: ROOT_PEER_ID.into(),
        body: "Background build finished".into(),
        timestamp_ms: 0,
        sender_meta: None,
        notification: None,
    };

    start_mailbox_turn(
        &mut app,
        std::slice::from_ref(&mail),
        &mut active_turn,
        &mut host,
    )
    .await;
    let session_id = app
        .session_id()
        .expect("mailbox materialized session")
        .to_owned();
    let after_mail = store
        .lock()
        .expect("lock store")
        .get_session(&session_id)
        .expect("get session")
        .expect("session exists");
    assert_eq!(after_mail.title, DEFAULT_SESSION_TITLE);

    store
        .lock()
        .expect("lock store")
        .update_title(&session_id, INTERACTIVE_PLACEHOLDER_TITLE)
        .expect("set placeholder title");
    start_mailbox_turn(
        &mut app,
        std::slice::from_ref(&mail),
        &mut active_turn,
        &mut host,
    )
    .await;
    let after_second_mail = store
        .lock()
        .expect("lock store")
        .get_session(&session_id)
        .expect("get session")
        .expect("session exists");
    assert_eq!(after_second_mail.title, INTERACTIVE_PLACEHOLDER_TITLE);
}

#[tokio::test]
async fn clear_and_archive_actions_refresh_welcome_recent_sessions() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let first = SessionSeed::new("Older session")
        .working_dir("/repo/ox")
        .seed_into(&store);
    let second = SessionSeed::new("Current session")
        .working_dir("/repo/ox")
        .seed_into(&store);
    store
        .set_updated_at(&first.id, 1_760_000_000_000)
        .expect("pin first updated_at");
    store
        .set_updated_at(&second.id, 1_760_000_060_000)
        .expect("pin second updated_at");
    let store = Arc::new(Mutex::new(store));

    let mut app = test_app()
        .with_cwd("/repo/ox")
        .with_session_id(&second.id)
        .with_session_store(Arc::clone(&store));
    let before_clear: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(before_clear, vec![first.id.as_str()]);

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    app.set_input("/clear".to_owned());
    let mut events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("handle /clear");
    let after_clear: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(after_clear, vec![second.id.as_str(), first.id.as_str()]);

    app.set_session_id(&second.id);
    app.set_input("/archive".to_owned());
    let mut archive_events = stream::iter([Ok(Event::Key(key(KeyCode::Enter)))]);
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut archive_events)
        .await
        .expect("handle /archive");
    let after_archive: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(after_archive, vec![first.id.as_str()]);
}

#[test]
fn agent_host_refresh_catalog_updates_agent_and_app_even_after_read_only_reload() {
    let dir = TempDir::new().expect("tempdir");
    let cache_path = dir.path().join("models.toml");
    let sources = CatalogSources {
        cache_path: Some(cache_path.clone()),
        user_path: None,
        project_path: None,
    };
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: "acme-pro-1".to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::High),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };
    let resolver = Arc::new(
        ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("primary".to_owned()),
            default_target,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            ModelCatalog::load_layers(&sources).expect("load catalog"),
        )
        .with_catalog_sources(sources),
    );
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .model("acme-pro-1")
        .build();
    agent.set_reasoning_effort(Some(ReasoningEffort::High));
    let mut host = AgentHost {
        agent,
        session_store: None,
        model_resolver: Some(Arc::clone(&resolver)),
        last_synced_catalog_gen: resolver.catalog_generation(),
        plugin_reloader: None,
        doctor_runner: None,
        cwd: dir.path().to_path_buf(),
        keyboard_enhancement: false,
    };
    let mut app = App::new("acme-pro-1").with_model_resolver(Arc::clone(&resolver));

    std::fs::write(
        &cache_path,
        indoc! {r#"
            [[models]]
            id = "acme-pro-1"
            name = "Acme Pro 1"
            provider_wire = "openai"
            context_window = 256000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]

            [models.pricing]
            input = 2.0
            output = 8.0
        "#},
    )
    .expect("write cache");

    // Simulate a read-only reload (for example /model or /effort) before host refresh.
    assert!(
        resolver
            .reload_catalog_if_changed()
            .expect("read-only reload")
    );
    assert_eq!(resolver.catalog_generation(), 1);

    host.refresh_catalog_if_changed(&mut app);
    assert_eq!(host.agent.config().context_window, Some(256_000));
    assert_eq!(
        host.agent.config().reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(app.model_display_name(), "Acme Pro 1");
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Medium));
}
