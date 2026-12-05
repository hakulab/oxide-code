use std::io;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use futures_util::stream;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use ox_core::agent::{AgentEvent, AgentEventStream, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;

use super::super::{EditorOutcome, LoopHandlers, run_loop};
use crate::app::{App, TranscriptEntry};

#[tokio::test]
async fn run_loop_invokes_rewind_callback_and_surfaces_errors() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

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
        .map(|ch| {
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )))
        })
        .collect();
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    ))));

    let mut events = Box::pin(stream::iter(key_events));
    let mut observed: Option<(usize, usize)> = None;

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |turn_index, messages| {
            observed = Some((turn_index, messages.len()));
            Err("sqlite locked".into())
        },
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should handle rewind cleanly");

    assert_eq!(observed, Some((1, 2)));
    assert_eq!(app.input(), "second");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "failed to rewind session: sqlite locked".into()
        ))
    );
}

#[tokio::test]
async fn run_loop_with_fork_handles_ok_none_and_error() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("test-model").with_messages(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ]);

    let mut raw_events = Vec::new();
    for cmd in ["/fork 0", "/fork", "/fork"] {
        for ch in cmd.chars() {
            raw_events.push(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            ))));
        }
        raw_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
    }
    let mut events = futures_util::stream::iter(raw_events);

    let mut call_idx = 0usize;
    super::super::run_loop_with_fork(
        &mut terminal,
        &mut app,
        &mut events,
        LoopHandlers {
            start_turn: |_, _| -> AgentEventStream { Box::pin(futures_util::stream::empty()) },
            on_rewind: |_: usize, _: &[Message]| Ok(()),
            open_editor: |_: &mut Terminal<TestBackend>, _: &str| {
                Ok(EditorOutcome::Updated(String::new()))
            },
            fork_session: |turn| {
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
            },
            switch_session: |_: &str| -> anyhow::Result<Vec<Message>> {
                anyhow::bail!("no session store configured")
            },
            on_compact: |_, _| -> super::super::CompactFuture<'_> {
                Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) })
            },
        },
    )
    .await
    .expect("run_loop_with_fork should succeed");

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
    let mut app = App::new("test-model").with_session_id("s-old");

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
    // 1. No session store configured.
    let mut no_store_app = App::new("test-model");
    super::super::handle_fork_session(&mut no_store_app, "s-src", &mut |_| {
        unreachable!("switch_session should not be called without a store")
    });
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to fork session s-src: no session store configured")
    ));

    // 2. With an in-memory session store.
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-src", "Source", "test-model", "/work")
            .unwrap();
        guard
            .append_message("s-src", &Message::user("hello"))
            .unwrap();
    }

    let mut app = App::new("test-model")
        .with_session_id("s-src")
        .with_session_store(Arc::clone(&store));

    // 2a. Missing source session fails during fork_session.
    super::super::handle_fork_session(&mut app, "s-missing", &mut |_| {
        unreachable!("switch_session should not be called when fork fails")
    });
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to fork session s-missing:")
    ));

    // 2b. Fork succeeds, but switch_session fails.
    super::super::handle_fork_session(&mut app, "s-src", &mut |_| anyhow::bail!("switch error"));
    assert_eq!(app.session_id(), Some("s-src"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("but failed to switch: switch error")
    ));

    // 2c. Fork and switch both succeed.
    let mut switched_to = None;
    super::super::handle_fork_session(&mut app, "s-src", &mut |new_id| {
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
