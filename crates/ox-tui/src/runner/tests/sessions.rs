use std::io;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::test_support::{AgentTestBuilder, SessionSeed};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::super::{
    EditorOutcome, fork_agent_session, rewind_agent_session, run_loop, switch_agent_session,
};
use super::{TestHost, run_test_loop};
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
            fork_session: Box::new(|turn: Option<usize>| {
                let current = call_idx;
                call_idx += 1;
                match current {
                    0 => {
                        assert_eq!(turn, Some(0));
                        Ok(Some(("fork-1".into(), Some(vec![Message::user("turn 0")]))))
                    }
                    1 => Ok(None),
                    _ => Err(anyhow::anyhow!("sqlite busy")),
                }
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

    super::super::handle_switch_session(&mut app, "s-missing", &mut |_| {
        anyhow::bail!("session not found")
    });
    assert_eq!(app.session_id(), Some("s-new"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to resume session s-missing: session not found")
    ));
}

#[test]
fn handle_fork_session_handles_missing_store_fork_error_switch_error_and_success() {
    use ox_core::session::ForkPoint;

    let mut no_store_app = test_app();
    super::super::handle_fork_session(
        &mut no_store_app,
        "s-src",
        ForkPoint::Head,
        None,
        &mut |_| unreachable!("switch_session should not be called without a store"),
    );
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to fork session s-src: no session store configured")
    ));

    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("s-src")
        .title("Source")
        .message(Message::user("hello"))]);
    app = app.with_session_id("s-src");

    super::super::handle_fork_session(&mut app, "s-missing", ForkPoint::Head, None, &mut |_| {
        unreachable!("switch_session should not be called when fork fails")
    });
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to fork session s-missing:")
    ));

    super::super::handle_fork_session(&mut app, "s-src", ForkPoint::Head, None, &mut |_| {
        anyhow::bail!("switch error")
    });
    assert_eq!(app.session_id(), Some("s-src"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("but failed to switch: switch error")
    ));

    let mut switched_to = None;
    super::super::handle_fork_session(&mut app, "s-src", ForkPoint::Head, None, &mut |new_id| {
        switched_to = Some(new_id.to_owned());
        Ok(vec![Message::user("hello")])
    });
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
    use ox_core::session::ForkPoint;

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
    let store_ref = Arc::clone(&store);
    super::super::handle_fork_session(
        &mut app,
        "s-src",
        ForkPoint::BeforeCompaction(1),
        Some("Source (epoch 1)"),
        &mut |new_id| {
            epoch_fork_id = Some(new_id.to_owned());
            let msgs = store_ref
                .lock()
                .expect("lock store")
                .load_hydrated_active_messages(new_id)?;
            Ok(msgs)
        },
    );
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
    assert_eq!(
        fork_agent_session(&mut detached, None).expect("detached fork"),
        None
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

    let (head_fork, head_synced) = fork_agent_session(&mut agent, None)
        .expect("fork at head")
        .expect("fork id");
    assert_ne!(head_fork, "s1");
    assert_eq!(head_synced, None);
    assert_eq!(agent.session().map(|(_, id)| id), Some(head_fork.as_str()));

    let (turn_fork, turn_synced) = fork_agent_session(&mut agent, Some(0))
        .expect("fork at turn 0")
        .expect("fork id");
    assert_ne!(turn_fork, head_fork);
    assert_eq!(turn_synced, Some(vec![Message::user("u0")]));
    assert_eq!(agent.session().map(|(_, id)| id), Some(turn_fork.as_str()));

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
