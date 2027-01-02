use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::session::{
    ConflictPolicy, FileRestoreEntryReport, FileRestoreOutcome, FileRestoreReport, RestoreConflict,
    RewindTarget, SessionStore,
};
use ox_core::test_support::TEST_MODEL;
use ox_protocol::plugin::FileChangeSnapshot;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;

use super::super::{LoopState, handle_app_action, run_loop};
use super::{RUN_LOOP_TEST_TIMEOUT, TestHost};
use crate::app::{AppAction, RewindMode, TranscriptEntry};
use crate::notices::NoticeSeverity;
use crate::runner::actions::format_file_restore_summary;
use crate::test_support::{key, test_app};

#[test]
fn format_file_restore_summary_reports_counts_paths_errors_and_bash_grammar() {
    let empty = FileRestoreReport::default();
    assert_eq!(format_file_restore_summary(&empty, None), None);

    let report = FileRestoreReport {
        entries: vec![
            FileRestoreEntryReport {
                path: PathBuf::from("/repo/src/ok.rs"),
                outcome: FileRestoreOutcome::Restored,
            },
            FileRestoreEntryReport {
                path: PathBuf::from("/repo/src/created.rs"),
                outcome: FileRestoreOutcome::Deleted,
            },
            FileRestoreEntryReport {
                path: PathBuf::from("/repo/src/conflicted.rs"),
                outcome: FileRestoreOutcome::SkippedConflict(RestoreConflict::DeletedExternally),
            },
            FileRestoreEntryReport {
                path: PathBuf::from("/repo/src/huge.bin"),
                outcome: FileRestoreOutcome::SkippedOversized,
            },
            FileRestoreEntryReport {
                path: PathBuf::from("/repo/src/err.rs"),
                outcome: FileRestoreOutcome::Failed("permission denied".into()),
            },
        ],
        bash_commands: vec!["cargo fmt".into()],
    };
    let summary = format_file_restore_summary(&report, Some(Path::new("/repo"))).expect("summary");
    assert!(summary.contains("restored 1 file"));
    assert!(summary.contains("deleted 1 created file"));
    assert!(summary.contains("skipped 1 conflicting file"));
    assert!(summary.contains("skipped 1 oversized file"));
    assert!(summary.contains("failed on 1 file"));
    assert!(summary.contains("src/conflicted.rs (conflict)"));
    assert!(summary.contains("src/huge.bin (oversized)"));
    assert!(summary.contains("src/err.rs (failed: permission denied)"));
    assert!(summary.contains("1 bash command was not undone."));
}

#[tokio::test]
async fn run_loop_rewind_with_file_snapshots_restores_chat_and_files_or_files_only() {
    let (dir, store, created_path, msgs) = seed_session_with_created_file_snapshot("s-snap");

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-snap");
    app.replace_transcript_from_messages(msgs.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "/rewind");
    _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    _ = tx.send(Ok(Event::Key(key(KeyCode::Down))));
    _ = tx.send(Ok(Event::Key(key(KeyCode::Down))));
    _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    send_input_line(&tx, "/quit");

    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    let host = TestHost::<TestBackend> {
        on_rewind: Box::new(|_| Err("should not rewind sqlite on FilesOnly".into())),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("timeout")
    .expect("run_loop");

    assert!(!created_path.exists(), "FilesOnly must delete created file");
    assert_eq!(app.messages().len(), 3, "FilesOnly must keep chat history");

    std::fs::write(&created_path, b"new content").expect("recreate");
    let mut app2 = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-snap");
    app2.replace_transcript_from_messages(msgs);
    let (tx2, mut rx2) = mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx2, "/rewind --no-prefill");
    _ = tx2.send(Ok(Event::Key(key(KeyCode::Enter))));
    _ = tx2.send(Ok(Event::Key(key(KeyCode::Enter))));
    send_input_line(&tx2, "/quit");

    let mut events2 = stream::poll_fn(move |cx| rx2.poll_recv(cx));
    let mut signals2 = stream::pending();
    let store_for_host = Arc::clone(&store);
    let host2 = TestHost::<TestBackend> {
        on_rewind: Box::new(move |turn_idx| {
            store_for_host
                .lock()
                .expect("lock store")
                .rewind("s-snap", RewindTarget::BeforeActiveUserTurn(turn_idx))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        super::RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app2, &mut events2, &mut signals2, host2),
    )
    .await
    .expect("timeout")
    .expect("run_loop");

    assert!(
        !created_path.exists(),
        "ChatAndFiles must delete created file"
    );
    assert_eq!(app2.messages(), [], "ChatAndFiles must rewind chat");
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .list_file_snapshots("s-snap")
            .expect("list snapshots"),
        Vec::new()
    );
    drop(dir);
}

#[tokio::test]
async fn run_loop_rewind_unpersisted_turn_snapshots_restores_without_store_rewind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let created_path = dir.path().join("unpersisted.txt");
    std::fs::write(&created_path, b"new content").expect("write created");

    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                "s-unpersisted",
                "Unpersisted",
                TEST_MODEL,
                dir.path().to_str().expect("utf8 path"),
            )
            .expect("create session");
        // Record snapshot WITHOUT persisting the turn's messages into SQLite.
        guard
            .record_file_snapshots(
                "s-unpersisted",
                "call-unpersisted",
                &[FileChangeSnapshot {
                    path: created_path.clone(),
                    existed: false,
                    staged_pre_path: None,
                    pre_size_bytes: None,
                    pre_mode: None,
                    oversized: false,
                    post_sha256: "fe32608c9ef5b6cf7e3f946480253ff76f24f4ec0678f3d0f07f9844cbff9601"
                        .into(),
                }],
            )
            .expect("record unlinked snapshot");
    }

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-unpersisted");
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "create unpersisted file");
    let tx_after = tx.clone();
    let host = TestHost::<TestBackend> {
        start_turn: Box::new(move |mut messages, _steering, _cancel| {
            messages.push(Message::assistant("done"));
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("done".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages,
                },
            ]))
        }),
        persist_turn_messages: Box::new(move |_, _, _| {
            // Fail persistence so the turn remains unpersisted (prefix_len == 0).
            send_input_line(&tx_after, "/rewind --no-prefill");
            _ = tx_after.send(Ok(Event::Key(key(KeyCode::Enter))));
            // Choose Chat + Files (index 0).
            _ = tx_after.send(Ok(Event::Key(key(KeyCode::Enter))));
            send_input_line(&tx_after, "/quit");
            Err("simulated persist failure".into())
        }),
        on_rewind: Box::new(|_| Err("must not call store rewind for unpersisted turn".into())),
        ..TestHost::default()
    };

    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("timeout")
    .expect("run_loop");

    assert!(
        !created_path.exists(),
        "unpersisted-turn rewind must delete created file from unlinked snapshot"
    );
    assert_eq!(
        app.messages(),
        [],
        "unpersisted turn must be rewound locally"
    );
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .list_file_snapshots("s-unpersisted")
            .expect("list snapshots"),
        Vec::new(),
        "unlinked snapshots must be discarded after rewinding unpersisted turn"
    );
}

#[tokio::test]
async fn run_loop_rewind_conflict_overlay_supports_skip_and_overwrite_policies() {
    for (label, choose_overwrite, expected_exists) in [
        ("SkipConflicting", false, true),
        ("OverwriteConflicting", true, false),
    ] {
        let (dir, store, created_path, msgs) =
            seed_session_with_created_file_snapshot("s-conflict");
        // Modify created.txt externally so its SHA-256 diverges from post_sha256.
        std::fs::write(&created_path, b"externally edited").expect("edit externally");

        let mut app = test_app()
            .with_session_store(Arc::clone(&store))
            .with_session_id("s-conflict");
        app.replace_transcript_from_messages(msgs);
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        send_input_line(&tx, "/rewind --no-prefill");
        // Confirm turn 0 in fullscreen rewind picker -> opens mode overlay.
        _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        // Confirm Chat + Files (index 0) -> opens conflict overlay.
        _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        // Conflict overlay: index 0 = Skip conflicting, index 1 = Overwrite conflicting.
        if choose_overwrite {
            _ = tx.send(Ok(Event::Key(key(KeyCode::Down))));
        }
        _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        send_input_line(&tx, "/quit");

        let store_for_host = Arc::clone(&store);
        let host = TestHost::<TestBackend> {
            on_rewind: Box::new(move |turn_idx| {
                store_for_host
                    .lock()
                    .expect("lock store")
                    .rewind("s-conflict", RewindTarget::BeforeActiveUserTurn(turn_idx))
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
            ..TestHost::default()
        };

        let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
        let mut signals = stream::pending();
        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        )
        .await
        .expect("timeout")
        .expect("run_loop");

        assert_eq!(
            created_path.exists(),
            expected_exists,
            "{label}: unexpected file existence after conflict restore"
        );
        if expected_exists {
            assert_eq!(
                std::fs::read(&created_path).expect("read kept file"),
                b"externally edited",
                "{label}: SkipConflicting must preserve external edits"
            );
        }
        assert_eq!(app.messages(), [], "{label}: chat history must be rewound");
        drop(dir);
    }
}

#[tokio::test]
async fn run_loop_rewind_bash_only_plan_rewinds_immediately_with_note() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let msgs = vec![
        Message::user("run command"),
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall {
                id: "call-bash".into(),
                name: "bash".into(),
                arguments: serde_json::json!({ "command": "echo hi" }),
                thought_signature: None,
                wire: None,
            }],
        ),
        Message::assistant("ran it"),
    ];
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                "s-bash",
                "Bash session",
                TEST_MODEL,
                dir.path().to_str().expect("utf8 path"),
            )
            .expect("create session");
        for msg in &msgs {
            guard.append_message("s-bash", msg).expect("append");
        }
    }

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-bash");
    app.replace_transcript_from_messages(msgs);
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    send_input_line(&tx, "/rewind --no-prefill");
    // Single Enter in rewind picker rewinds immediately without a mode overlay.
    _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    send_input_line(&tx, "/quit");

    let store_for_host = Arc::clone(&store);
    let host = TestHost::<TestBackend> {
        on_rewind: Box::new(move |turn_idx| {
            store_for_host
                .lock()
                .expect("lock store")
                .rewind("s-bash", RewindTarget::BeforeActiveUserTurn(turn_idx))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }),
        ..TestHost::default()
    };

    let mut events = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut signals = stream::pending();
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("timeout")
    .expect("run_loop");

    assert!(app.overlay().is_none());
    assert_eq!(app.messages(), []);
    assert!(
        app.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::System(msg)
                if msg == "Note: 1 bash command was in the rewound turns and not undone."
        )),
        "bash-only rewind must note un-undone bash commands: {:?}",
        app.entries()
    );
}

#[tokio::test]
async fn run_loop_rewind_file_restore_error_aborts_before_chat_mutation() {
    let (_dir, store, _created_path, msgs) = seed_session_with_created_file_snapshot("s-err");
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-err");
    app.replace_transcript_from_messages(msgs.clone());

    // Delete the session out from under the store right before executing restore so
    // `execute_rewind_file_restore` fails with SessionError::NotFound.
    store
        .lock()
        .expect("lock store")
        .delete_session("s-err")
        .expect("delete session");

    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    let mut host = TestHost::<TestBackend> {
        on_rewind: Box::new(|_| panic!("on_rewind must not be called when file restore fails")),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 16), &mut app, &host);
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::ExecuteRewind {
                turn_index: 0,
                prefill: false,
                mode: RewindMode::ChatAndFiles,
                conflict_policy: ConflictPolicy::SkipConflicting,
            },
        )
        .await
        .expect("handle ExecuteRewind");
    }

    assert_eq!(
        app.messages(),
        msgs.as_slice(),
        "failed file restore must abort before mutating chat history"
    );
    let notice = app
        .notices()
        .get("session.rewind")
        .expect("rewind error notice");
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert!(
        notice.message.contains("Failed to restore files:"),
        "expected file restore error notice, got: {}",
        notice.message
    );
}

#[tokio::test]
async fn run_loop_daemon_rewind_invokes_host_on_rewind_when_prefix_len_is_zero() {
    let mut app = test_app()
        .with_daemon_mode(true)
        .with_session_id("s-daemon");
    app.replace_transcript_from_messages(vec![
        Message::user("first"),
        Message::assistant("reply 1"),
        Message::user("second"),
        Message::assistant("reply 2"),
    ]);

    let rewound_turns = Arc::new(Mutex::new(Vec::new()));
    let rewound_turns_cb = Arc::clone(&rewound_turns);
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    let mut host = TestHost::<TestBackend> {
        daemon_mode: true,
        on_rewind: Box::new(move |turn_idx| {
            rewound_turns_cb.lock().expect("lock turns").push(turn_idx);
            Ok(())
        }),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 16), &mut app, &host);
    state.turn_persistence.reset(0);
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::Rewind {
                turn_index: 1,
                prefill: false,
            },
        )
        .await
        .expect("handle RewindToTurn");
    }

    assert_eq!(*rewound_turns.lock().expect("lock turns"), vec![1]);
    assert_eq!(app.messages().len(), 2);
}

fn seed_session_with_created_file_snapshot(
    session_id: &str,
) -> (
    tempfile::TempDir,
    Arc<Mutex<SessionStore>>,
    PathBuf,
    Vec<Message>,
) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let created_path = dir.path().join("created.txt");
    std::fs::write(&created_path, b"new content").expect("write created");
    let msgs = vec![
        Message::user("create file"),
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall {
                id: "call-create".into(),
                name: "write".into(),
                arguments: serde_json::json!({ "path": "created.txt" }),
                thought_signature: None,
                wire: None,
            }],
        ),
        Message::assistant("done"),
    ];
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                session_id,
                "Snap session",
                TEST_MODEL,
                dir.path().to_str().expect("utf8 path"),
            )
            .expect("create session");
        guard
            .record_file_snapshots(
                session_id,
                "call-create",
                &[FileChangeSnapshot {
                    path: created_path.clone(),
                    existed: false,
                    staged_pre_path: None,
                    pre_size_bytes: None,
                    pre_mode: None,
                    oversized: false,
                    post_sha256: "fe32608c9ef5b6cf7e3f946480253ff76f24f4ec0678f3d0f07f9844cbff9601"
                        .into(),
                }],
            )
            .expect("record snapshot");
        for msg in &msgs {
            guard.append_message(session_id, msg).expect("append");
        }
    }
    (dir, store, created_path, msgs)
}

fn send_input_line(tx: &mpsc::UnboundedSender<io::Result<Event>>, line: &str) {
    for ch in line.chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");
}
