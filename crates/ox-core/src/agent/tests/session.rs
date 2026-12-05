use std::sync::{Arc, Mutex};

use tempfile::tempdir;

use super::super::{Agent, AgentConfig};
use crate::client::Wire;
use crate::message::Message;
use crate::session::{SessionError, SessionStore};
use crate::test_support::ScriptedWire;
use crate::tools::{ToolContext, ToolRegistry};

#[test]
fn agent_rewind_to_user_message_preserves_history_on_storage_error() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-1", "Rewind", "claude-sonnet-5-5", "/work")
        .expect("create session");

    let history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
        Message::assistant("reply 1"),
    ];
    {
        let guard = store.lock().expect("lock store");
        for msg in &history {
            guard
                .append_message("session-1", msg)
                .expect("append history message");
        }
    }

    let mut agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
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
    let mut agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_history(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ]);

    let removed = agent.rewind_to_user_message(0).expect("rewind in memory");
    assert_eq!(removed, 2);
    assert_eq!(agent.history(), &[Message::user("turn 0")]);
}

#[test]
fn agent_rewind_before_user_message_syncs_session_and_clears_on_zero() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("session-1", "Chat", "claude-sonnet-5-5", "/work")
            .expect("create session");
        for msg in [
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
            Message::assistant("reply 1"),
        ] {
            guard
                .append_message("session-1", &msg)
                .expect("append message");
        }
    }

    let mut agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_history(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
        Message::assistant("reply 1"),
    ])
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
fn agent_rewind_to_user_message_preserves_history_when_sqlite_fails_or_in_memory_oob() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ];

    let mut agent_with_missing_session = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_session(store, "missing-session")
    .with_history(history.clone());

    let sqlite_err = agent_with_missing_session
        .rewind_to_user_message(0)
        .expect_err("missing session in store");
    assert!(matches!(
        sqlite_err,
        SessionError::NotFound { id } if id == "missing-session"
    ));
    assert_eq!(agent_with_missing_session.history(), history.as_slice());

    let mut in_memory_agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_history(vec![Message::user("turn 0"), Message::assistant("reply 0")]);

    let oob_err = in_memory_agent
        .rewind_to_user_message(1)
        .expect_err("out of bounds in-memory rewind");
    assert!(matches!(
        oob_err,
        SessionError::InvalidRewindTarget {
            session_id,
            user_turn_index: 1,
            available_turns: 1,
        } if session_id.is_empty()
    ));
    assert_eq!(
        in_memory_agent.history(),
        &[Message::user("turn 0"), Message::assistant("reply 0")]
    );
}

#[test]
fn agent_set_history_and_append_session_message() {
    let dir = tempdir().expect("create tempdir");
    let mut agent = Agent::new(
        Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    agent.set_history(vec![Message::user("hello")]);
    assert_eq!(agent.history(), &[Message::user("hello")]);
    agent
        .append_session_message(&Message::assistant("no-op"))
        .expect("no-op without session");

    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-1", "Append", "claude-sonnet-5-5", "/work")
        .expect("create session");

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
fn agent_fork_session_handles_full_turn_detached_and_errors() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(Vec::new()));
    let mut detached = Agent::new(
        Arc::clone(&wire),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path().to_path_buf()),
        AgentConfig::new("claude-sonnet-5-5"),
    );
    assert_eq!(detached.fork_session(None).expect("detached fork"), None);

    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("session-1", "Fork", "claude-sonnet-5-5", "/work")
            .expect("create session");
        guard
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append turn 0");
        guard
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append reply 0");
        guard
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append turn 1");
    }

    let initial_history = vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ];
    let mut agent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path().to_path_buf()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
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
    let wire = Arc::new(ScriptedWire::new(vec![]));

    // Without an attached session, session_store() is None and switch_session() returns NotFound.
    let mut detached = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );
    assert!(detached.session_store().is_none());
    let err = detached
        .switch_session("missing")
        .expect_err("detached agent cannot switch sessions");
    assert!(matches!(
        err,
        crate::session::SessionError::NotFound { ref id } if id == "missing"
    ));

    // Attach a store with two sessions and verify session_store() and switch_session().
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s1", "First", "mock-model", "/work")
            .unwrap();
        guard.append_message("s1", &Message::user("u1")).unwrap();
        guard
            .append_message("s1", &Message::assistant("a1"))
            .unwrap();
        guard
            .create_session("s2", "Second", "mock-model", "/work")
            .unwrap();
        guard.append_message("s2", &Message::user("u2")).unwrap();
        guard
            .append_message("s2", &Message::assistant("a2"))
            .unwrap();
    }

    let mut agent = Agent::new(
        wire as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    )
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
        crate::session::SessionError::NotFound { ref id } if id == "no-such-session"
    ));
    assert_eq!(agent.history(), loaded.as_slice());
}
