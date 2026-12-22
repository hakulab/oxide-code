use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::session::{
    FileRestoreEntryReport, FileRestoreOutcome, FileRestoreReport, RestoreConflict, RewindTarget,
    SessionStore,
};
use ox_protocol::plugin::FileChangeSnapshot;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;

use super::TestHost;
use crate::runner::actions::format_file_restore_summary;
use crate::runner::run_loop;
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
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "call-create".into(),
                name: "write".into(),
                arguments: serde_json::json!({ "path": "created.txt" }),
                thought_signature: None,
            }],
        },
        Message::assistant("done"),
    ];
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                session_id,
                "Snap session",
                ox_core::test_support::TEST_MODEL,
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
