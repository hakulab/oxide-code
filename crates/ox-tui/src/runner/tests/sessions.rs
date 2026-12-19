use std::io;
use std::sync::Arc;

use anyhow::{anyhow, bail};
use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, steering_channel};
use ox_core::client::StopReason;
use ox_core::compaction::{CompactionOutcome, CompactionTrigger};
use ox_core::mailbox::{AgentMailbox, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::session::ForkPoint;
use ox_core::subagent::AgentSpawner;
use ox_core::test_support::{AgentTestBuilder, SessionSeed};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::super::{EditorOutcome, rewind_agent_session, run_loop, switch_agent_session};
use super::{TestHost, fork_from_store, run_test_loop, test_forked_session};
use crate::app::TranscriptEntry;
use crate::test_support::{key, test_app, test_app_with_sessions};

#[tokio::test]
async fn run_loop_invokes_rewind_callback_and_surfaces_errors() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();

    app.submit_user_message("first".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first"), Message::assistant("reply 1")],
    });
    app.submit_user_message("second".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![
            Message::user("first"),
            Message::assistant("reply 1"),
            Message::user("second"),
            Message::assistant("reply 2"),
        ],
    });

    let mut key_events: Vec<io::Result<Event>> = "/rewind"
        .chars()
        .map(|ch| Ok(Event::Key(key(ch))))
        .collect();
    key_events.push(Ok(Event::Key(key(KeyCode::Enter))));
    key_events.push(Ok(Event::Key(key(KeyCode::Down))));
    key_events.push(Ok(Event::Key(key(KeyCode::Enter))));

    let mut events = Box::pin(stream::iter(key_events));
    let mut observed: Option<usize> = None;

    run_test_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _, _| Box::pin(stream::empty()),
        |turn_index| {
            observed = Some(turn_index);
            Err("sqlite locked".into())
        },
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should handle rewind cleanly");

    assert_eq!(observed, Some(1));
    assert_eq!(app.messages().len(), 2);
    assert_eq!(app.input(), "second");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "failed to rewind session: sqlite locked".into()
        ))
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
    for cmd in ["/fork 0", "/fork", "/fork"] {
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
                Ok(vec![Message::user("turn 0")])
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

#[test]
fn handle_switch_session_updates_state_and_reports_errors() {
    let mut app = test_app().with_session_id("s-old");

    super::super::handle_switch_session(&mut app, "s-new", &mut |id| {
        assert_eq!(id, "s-new");
        Ok(vec![Message::user("hello"), Message::assistant("world")])
    });
    assert_eq!(app.session_id(), Some("s-new"));
    assert_eq!(
        app.messages(),
        &[Message::user("hello"), Message::assistant("world")]
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Resumed session s-new".into()))
    );

    super::super::handle_switch_session(&mut app, "s-missing", &mut |_| bail!("session not found"));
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
            Ok(vec![Message::user("hello")])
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
            let msgs = store_switch
                .lock()
                .expect("lock store")
                .load_hydrated_active_messages(new_id)?;
            Ok(msgs)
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

#[test]
fn agent_session_helpers_cover_rewind_fork_switch_and_detached_paths() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let mut detached = AgentTestBuilder::new(dir.path()).build();
    assert_eq!(rewind_agent_session(&detached, 0), Ok(()));
    assert!(
        AgentSpawner::from_agent(&detached)
            .fork_session("s-missing", ForkPoint::Head, None)
            .is_err()
    );
    assert!(
        switch_agent_session(&mut detached, "s-missing")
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

    assert!(rewind_agent_session(&agent, 5).is_err());
    rewind_agent_session(&agent, 1).expect("rewind before turn 1");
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
    switch_agent_session(&mut agent, &head_fork.record.id).expect("switch to head fork");
    assert_eq!(
        agent.session().map(|(_, id)| id),
        Some(head_fork.record.id.as_str())
    );

    let turn_fork = AgentSpawner::from_agent(&agent)
        .fork_session(&head_fork.record.id, ForkPoint::UserTurn(0), None)
        .expect("fork at turn 0");
    assert_ne!(turn_fork.record.id, head_fork.record.id);
    assert_eq!(turn_fork.messages, vec![Message::user("u0")]);
    switch_agent_session(&mut agent, &turn_fork.record.id).expect("switch to turn fork");
    assert_eq!(
        agent.session().map(|(_, id)| id),
        Some(turn_fork.record.id.as_str())
    );

    let switched = switch_agent_session(&mut agent, "s2").expect("switch to s2");
    assert_eq!(
        switched,
        vec![Message::user("u2"), Message::assistant("a2")]
    );
    assert_eq!(agent.session().map(|(_, id)| id), Some("s2"));

    assert!(
        switch_agent_session(&mut agent, "no-such-session")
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
        Ok(vec![Message::user("resumed")])
    });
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
        switch_session: Box::new(|_| Ok(vec![Message::user("resumed")])),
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

#[test]
fn resume_and_manual_compact_project_compaction_summary_card_identically() {
    let wrapped_summary = indoc! {r#"
        <compaction-summary>
        Prior session work summarized.

        <archived-transcript session="s-compact" seq="1..=4" command="ox sessions show s-compact --full" />
        </compaction-summary>"#
    };
    let active_messages = vec![
        Message::user(wrapped_summary),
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
        Ok(resumed_messages.clone())
    });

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
                summary: wrapped_summary.to_owned(),
                trigger: CompactionTrigger::Manual,
                compacted_prefix_len: 4,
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

#[test]
fn switch_session_and_replacing_fork_reset_usage_context() {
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
        Ok(vec![Message::user("fresh")])
    });
    assert_eq!(
        switch_app.latest_context_tokens(),
        0,
        "switching sessions must reset stale usage context"
    );

    let (mut fork_app, store) =
        test_app_with_sessions([SessionSeed::new("s-src").messages([Message::user("hello")])]);
    fork_app = fork_app.with_session_id("s-src");
    fork_app.apply_agent_event(AgentEvent::TurnUsage(usage));
    assert!(fork_app.latest_context_tokens() > 0);

    let store_fork = Arc::clone(&store);
    let mut host = TestHost::<TestBackend> {
        fork_session: Box::new(move |source_id, at, title| {
            fork_from_store(&store_fork, source_id.unwrap_or("s-src"), at, title)
        }),
        switch_session: Box::new(|_| Ok(vec![Message::user("hello")])),
        ..TestHost::default()
    };
    super::super::handle_fork_session(&mut fork_app, "s-src", ForkPoint::Head, None, &mut host);
    assert_eq!(
        fork_app.latest_context_tokens(),
        0,
        "replacing fork must reset stale usage context"
    );
}
