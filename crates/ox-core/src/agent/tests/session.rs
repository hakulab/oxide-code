use std::sync::{Arc, Mutex};

use tempfile::tempdir;

use super::{empty_agent, seeded_session_store};
use crate::message::Message;
use crate::session::{SessionError, SessionStore};

#[test]
fn agent_set_history_and_append_session_message() {
    let dir = tempdir().expect("create tempdir");
    let mut agent = empty_agent(dir.path());

    agent.set_history(vec![Message::user("hello")]);
    assert_eq!(agent.history(), &[Message::user("hello")]);
    agent
        .append_session_message(&Message::assistant("no-op"))
        .expect("no-op without session");

    let store = seeded_session_store("session-1", "Append", &[], None);

    let agent = agent.with_session(Arc::clone(&store), "session-1");
    agent
        .append_session_message(&Message::user("persisted"))
        .expect("append to session");
    let loaded = store
        .lock()
        .expect("lock store")
        .load_messages("session-1")
        .expect("load messages");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].message, Message::user("persisted"));
}

#[test]
fn agent_rewind_to_user_message_preserves_history_on_storage_error() {
    let dir = tempdir().expect("create tempdir");
    let history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
        Message::assistant("reply 1"),
    ];
    let store = seeded_session_store("session-1", "Rewind", &history, None);

    let mut agent = empty_agent(dir.path())
        .with_session(Arc::clone(&store), "session-1")
        .with_history(history.clone());

    let err = agent
        .rewind_to_user_message(5)
        .expect_err("out of bounds rewind");
    assert!(matches!(
        err,
        SessionError::InvalidRewindTarget {
            user_turn_index: 5,
            available_turns: 2,
            ..
        }
    ));
    assert_eq!(agent.history(), history.as_slice());

    let deleted = agent.rewind_to_user_message(0).expect("rewind to turn 0");
    assert_eq!(deleted, 3);
    assert_eq!(agent.history(), &[Message::user("turn 0")]);
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load messages")
            .len(),
        1
    );

    agent.history_mut().push(Message::assistant("new reply"));
    assert_eq!(agent.history().len(), 2);
}

#[test]
fn agent_rewind_without_session_store_truncates_in_memory_history() {
    let dir = tempdir().expect("create tempdir");
    let mut agent = empty_agent(dir.path()).with_history(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ]);

    let oob_err = agent
        .rewind_to_user_message(2)
        .expect_err("out of bounds in-memory rewind");
    assert!(matches!(
        oob_err,
        SessionError::InvalidRewindTarget {
            session_id,
            user_turn_index: 2,
            available_turns: 2,
        } if session_id.is_empty()
    ));
    assert_eq!(agent.history().len(), 3);

    let removed = agent.rewind_to_user_message(0).expect("rewind in memory");
    assert_eq!(removed, 2);
    assert_eq!(agent.history(), &[Message::user("turn 0")]);
}

#[test]
fn agent_rewind_to_user_message_preserves_history_when_sqlite_fails() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ];

    let mut agent = empty_agent(dir.path())
        .with_session(store, "missing-session")
        .with_history(history.clone());

    let sqlite_err = agent
        .rewind_to_user_message(0)
        .expect_err("missing session in store");
    assert!(matches!(
        sqlite_err,
        SessionError::NotFound { id } if id == "missing-session"
    ));
    assert_eq!(agent.history(), history.as_slice());
}

#[test]
fn agent_rewind_before_user_message_syncs_session_and_clears_on_zero() {
    let dir = tempdir().expect("create tempdir");
    let history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
        Message::assistant("reply 1"),
    ];
    let store = seeded_session_store("session-1", "Chat", &history, None);

    let mut agent = empty_agent(dir.path())
        .with_history(history)
        .with_session(Arc::clone(&store), "session-1");

    let deleted = agent
        .rewind_before_user_message(1)
        .expect("rewind before turn 1");
    assert_eq!(deleted, 2);
    assert_eq!(
        agent.history(),
        &[Message::user("turn 0"), Message::assistant("reply 0")]
    );
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load messages")
            .len(),
        2
    );

    let cleared = agent
        .rewind_before_user_message(0)
        .expect("rewind before turn 0");
    assert_eq!(cleared, 2);
    assert_eq!(agent.history(), []);
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load messages")
            .len(),
        0
    );
}

#[test]
fn agent_fork_session_handles_full_turn_detached_and_errors() {
    let dir = tempdir().expect("create tempdir");
    let mut detached = empty_agent(dir.path());
    assert_eq!(detached.fork_session(None).expect("detached fork"), None);

    let initial_history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ];
    let store = seeded_session_store("session-1", "Fork", &initial_history, None);

    let mut agent = empty_agent(dir.path())
        .with_session(Arc::clone(&store), "session-1")
        .with_history(initial_history);

    let err = agent
        .fork_session(Some(5))
        .expect_err("out of range turn must fail");
    assert!(matches!(err, SessionError::InvalidRewindTarget { .. }));
    assert_eq!(agent.history().len(), 3);

    let full_fork = agent
        .fork_session(None)
        .expect("full fork")
        .expect("fork id");
    assert_ne!(full_fork, "session-1");
    assert_eq!(agent.history().len(), 3);

    let turn_fork = agent
        .fork_session(Some(0))
        .expect("fork at turn 0")
        .expect("fork id");
    assert_ne!(turn_fork, full_fork);
    assert_eq!(agent.history(), &[Message::user("turn 0")]);
    let stored = store
        .lock()
        .expect("lock store")
        .load_messages(&turn_fork)
        .expect("load forked messages");
    assert_eq!(stored.len(), 1);
}

#[test]
fn agent_session_store_and_switch_session_cover_valid_and_error_paths() {
    let dir = tempdir().unwrap();

    // Without an attached session, session_store() is None and switch_session() returns NotFound.
    let mut detached = empty_agent(dir.path());
    assert!(detached.session_store().is_none());
    let err = detached
        .switch_session("missing")
        .expect_err("detached agent cannot switch sessions");
    assert!(matches!(
        err,
        SessionError::NotFound { ref id } if id == "missing"
    ));

    // Attach a store with two sessions and verify session_store() and switch_session().
    let store = seeded_session_store(
        "s1",
        "First",
        &[Message::user("u1"), Message::assistant("a1")],
        None,
    );
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s2", "Second", "mock-model", "/work")
            .unwrap();
        guard.append_message("s2", &Message::user("u2")).unwrap();
        guard
            .append_message("s2", &Message::assistant("a2"))
            .unwrap();
    }

    let mut agent = empty_agent(dir.path())
        .with_session(Arc::clone(&store), "s1")
        .with_history(vec![Message::user("u1"), Message::assistant("a1")]);

    let attached_store = agent.session_store().expect("session store attached");
    assert!(Arc::ptr_eq(attached_store, &store));

    let loaded = agent.switch_session("s2").expect("switch to s2");
    assert_eq!(loaded, vec![Message::user("u2"), Message::assistant("a2")]);
    assert_eq!(agent.history(), loaded.as_slice());

    // Appending after switching writes to the newly active session ("s2").
    agent
        .append_session_message(&Message::user("u3"))
        .expect("append to s2");
    let s2_messages = store.lock().unwrap().load_active_messages("s2").unwrap();
    assert_eq!(s2_messages.len(), 3);

    // Switching to a nonexistent session returns NotFound and leaves history unchanged.
    let err = agent
        .switch_session("no-such-session")
        .expect_err("missing session should fail");
    assert!(matches!(
        err,
        SessionError::NotFound { ref id } if id == "no-such-session"
    ));
    assert_eq!(agent.history(), loaded.as_slice());
}
