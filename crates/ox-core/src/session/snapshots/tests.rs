use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;

use indoc::indoc;
use ox_protocol::plugin::FileChangeSnapshot;
use rusqlite::Connection;
use serde_json::json;
use tempfile::{TempDir, tempdir};

use super::{ActiveTurnFileCounts, ConflictPolicy, RestoreConflict, RestoreOp};
use crate::message::{ContentBlock, Message, Role};
use crate::session::schema::{CURRENT_SCHEMA_VERSION, sha256_hex};
use crate::session::{ForkPoint, PrunePolicy, RewindTarget, SessionStore};

#[test]
fn migrates_v1_database_to_v2_with_file_snapshots_table_and_indexes() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");

    {
        let conn = Connection::open(&db_path).expect("open v1 db");
        conn.execute_batch(indoc! {"
            PRAGMA foreign_keys = ON;
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE (session_id, seq)
            );
            CREATE TABLE blobs (
                sha256 TEXT PRIMARY KEY,
                media_type TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                data BLOB NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE compactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                trigger TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
            VALUES ('s1', 'Legacy', 'm', '/tmp', 1, 1);
            PRAGMA user_version = 1;
        "})
            .expect("seed v1 schema");
    }

    let store = SessionStore::open(&db_path).expect("open and migrate to v2");
    assert_eq!(
        store.get_session("s1").expect("get").unwrap().title,
        "Legacy"
    );
    assert_eq!(store.list_file_snapshots("s1").expect("list"), Vec::new());

    let conn = Connection::open(&db_path).expect("reopen raw");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
}

#[test]
fn mid_turn_ingestion_links_on_append_and_restores_edited_new_binary_and_oversized() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = SessionStore::open(&db_path).expect("open store");
    store
        .create_session("s1", "Demo", "m", dir.path().to_str().unwrap())
        .expect("create session");

    let edited = dir.path().join("edited.rs");
    let created = dir.path().join("created.rs");
    let binary = dir.path().join("binary.dat");
    let oversized = dir.path().join("huge.bin");

    let pre_edited = b"fn main() { println!(\"v0\"); }\n";
    let post_edited = b"fn main() { println!(\"v1\"); }\n";
    let pre_binary: [u8; 6] = [0xff, 0x00, 0xfe, 0x01, 0x80, 0x7f];
    let post_binary = b"now utf8";

    fs::write(&edited, post_edited).expect("write edited");
    fs::set_permissions(&edited, Permissions::from_mode(0o644)).expect("chmod edited");
    fs::write(&created, b"new file").expect("write created");
    fs::write(&binary, post_binary).expect("write binary");
    fs::write(&oversized, b"small replacement").expect("write oversized");

    let snapshots = vec![
        staged_existing_snapshot(&dir, &edited, "snap-edited", pre_edited, 0o750, post_edited),
        new_file_snapshot(&created, b"new file"),
        staged_existing_snapshot(
            &dir,
            &binary,
            "snap-binary",
            &pre_binary,
            0o600,
            post_binary,
        ),
        oversized_snapshot(&oversized, 12 * 1024 * 1024, b"small replacement"),
    ];

    assert_eq!(
        store
            .record_file_snapshots("s1", "call-1", &snapshots)
            .expect("record snapshots"),
        4
    );

    // Before assistant message is persisted, snapshots are unlinked (`turn_seq IS NULL`).
    let unpersisted_plan = store
        .plan_file_restore_for_unpersisted_turn("s1")
        .expect("plan unpersisted");
    assert_eq!(unpersisted_plan.entries.len(), 4);

    // Persisting the turn links `turn_seq` to the assistant message containing `call-1`.
    let turn_messages = vec![
        Message::user("apply changes"),
        assistant_with_tool_calls(vec![
            ("call-1", "edit", json!({})),
            ("call-bash", "bash", json!({ "command": "cargo fmt" })),
        ]),
        tool_result_message("call-1", "ok"),
        Message::assistant("Done."),
    ];
    store
        .append_turn_messages("s1", &turn_messages, 0, false)
        .expect("append turn");

    // Reload from SQLite to confirm persistence across reopen.
    drop(store);
    let reopened = SessionStore::open(&db_path).expect("reopen store");

    let listed = reopened.list_file_snapshots("s1").expect("list");
    assert_eq!(listed.len(), 4);
    assert!(listed.iter().all(|row| row.turn_seq == Some(1)));

    let counts = reopened
        .active_turn_file_change_counts("s1")
        .expect("counts");
    assert_eq!(
        counts,
        ActiveTurnFileCounts {
            per_turn: vec![4],
            cumulative_from: vec![4],
        }
    );

    let plan = reopened
        .plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(0))
        .expect("plan restore");
    assert_eq!(plan.entries.len(), 4);
    assert!(!plan.has_conflicts());
    assert_eq!(plan.bash_commands, vec!["cargo fmt".to_owned()]);

    let report = reopened
        .execute_file_restore(&plan, ConflictPolicy::SkipConflicting)
        .expect("execute restore");
    assert_eq!(report.restored_count(), 2);
    assert_eq!(report.deleted_count(), 1);
    assert_eq!(report.skipped_oversized_count(), 1);
    assert_eq!(report.failed_count(), 0);
    assert_eq!(report.bash_commands, vec!["cargo fmt".to_owned()]);

    assert_eq!(fs::read(&edited).expect("read edited"), pre_edited);
    assert_eq!(
        fs::metadata(&edited).expect("meta").permissions().mode() & 0o777,
        0o750
    );
    assert!(!created.exists());
    assert_eq!(fs::read(&binary).expect("read binary"), pre_binary);
    assert_eq!(
        fs::read(&oversized).expect("read oversized"),
        b"small replacement"
    );
}

#[test]
fn coalesces_multiple_edits_and_deleted_then_recreated_paths() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", "m", "/tmp")
        .expect("create");

    let file = dir.path().join("multi.txt");
    fs::write(&file, b"v2").expect("write v2");

    let staged_v0 = write_staged_file(&dir, "v0", b"v0");
    store
        .record_file_snapshots(
            "s1",
            "c1",
            &[FileChangeSnapshot {
                path: file.clone(),
                existed: true,
                staged_pre_path: Some(staged_v0),
                pre_size_bytes: Some(2),
                pre_mode: Some(0o644),
                oversized: false,
                post_sha256: sha256_hex(b"v1"),
            }],
        )
        .expect("record c1");
    store
        .append_message("s1", &Message::user("turn 1"))
        .expect("u1");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "edit", json!({}))]),
        )
        .expect("a1");

    // Simulate file deleted externally then recreated in turn 2.
    store
        .record_file_snapshots(
            "s1",
            "c2",
            &[FileChangeSnapshot {
                path: file.clone(),
                existed: false,
                staged_pre_path: None,
                pre_size_bytes: None,
                pre_mode: None,
                oversized: false,
                post_sha256: sha256_hex(b"v2"),
            }],
        )
        .expect("record c2");
    store
        .append_message("s1", &Message::user("turn 2"))
        .expect("u2");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c2", "write", json!({}))]),
        )
        .expect("a2");

    let counts = store.active_turn_file_change_counts("s1").expect("counts");
    assert_eq!(counts.per_turn, vec![1, 1]);
    // Both turns touched the same file, so cumulative distinct count is 1.
    assert_eq!(counts.cumulative_from, vec![1, 1]);

    // Rewinding before turn 1 restores v0 (earliest) and checks v2 (latest).
    let plan_t0 = store
        .plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(0))
        .expect("plan t0");
    assert_eq!(plan_t0.entries.len(), 1);
    assert!(!plan_t0.has_conflicts());
    assert!(matches!(
        plan_t0.entries[0].op,
        RestoreOp::RestoreContent { .. }
    ));

    // Rewinding before turn 2 deletes the recreated file.
    let plan_t1 = store
        .plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(1))
        .expect("plan t1");
    assert_eq!(plan_t1.entries.len(), 1);
    assert!(!plan_t1.has_conflicts());
    assert_eq!(plan_t1.entries[0].op, RestoreOp::DeleteCreated);

    let report = store
        .execute_file_restore(&plan_t0, ConflictPolicy::SkipConflicting)
        .expect("restore v0");
    assert_eq!(report.restored_count(), 1);
    assert_eq!(fs::read(&file).expect("read"), b"v0");
}

#[test]
fn detects_external_modifications_and_deletions_and_respects_conflict_policy() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", "m", "/tmp")
        .expect("create");

    let modified_path = dir.path().join("mod.txt");
    let deleted_path = dir.path().join("del.txt");
    let clean_path = dir.path().join("clean.txt");

    fs::write(&modified_path, b"user-edited-externally").expect("write mod");
    fs::write(&clean_path, b"after").expect("write clean");

    let staged_mod = write_staged_file(&dir, "s-mod", b"before-mod");
    let staged_del = write_staged_file(&dir, "s-del", b"before-del");
    let staged_clean = write_staged_file(&dir, "s-clean", b"before-clean");

    store
        .record_file_snapshots(
            "s1",
            "c1",
            &[
                FileChangeSnapshot {
                    path: modified_path.clone(),
                    existed: true,
                    staged_pre_path: Some(staged_mod),
                    pre_size_bytes: Some(10),
                    pre_mode: Some(0o644),
                    oversized: false,
                    post_sha256: sha256_hex(b"after-mod"),
                },
                FileChangeSnapshot {
                    path: deleted_path.clone(),
                    existed: true,
                    staged_pre_path: Some(staged_del),
                    pre_size_bytes: Some(10),
                    pre_mode: Some(0o644),
                    oversized: false,
                    post_sha256: sha256_hex(b"after-del"),
                },
                FileChangeSnapshot {
                    path: clean_path.clone(),
                    existed: true,
                    staged_pre_path: Some(staged_clean),
                    pre_size_bytes: Some(12),
                    pre_mode: Some(0o644),
                    oversized: false,
                    post_sha256: sha256_hex(b"after"),
                },
            ],
        )
        .expect("record");
    store
        .append_message("s1", &Message::user("edit"))
        .expect("u");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "edit", json!({}))]),
        )
        .expect("a");

    let plan = store
        .plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(0))
        .expect("plan");
    assert_eq!(plan.conflict_count(), 2);

    let mod_entry = plan
        .entries
        .iter()
        .find(|e| e.path == modified_path)
        .unwrap();
    assert!(matches!(
        mod_entry.conflict,
        Some(RestoreConflict::ModifiedExternally { .. })
    ));
    let del_entry = plan
        .entries
        .iter()
        .find(|e| e.path == deleted_path)
        .unwrap();
    assert_eq!(del_entry.conflict, Some(RestoreConflict::DeletedExternally));

    // SkipConflicting restores only the clean file.
    let skip_report = store
        .execute_file_restore(&plan, ConflictPolicy::SkipConflicting)
        .expect("skip");
    assert_eq!(skip_report.restored_count(), 1);
    assert_eq!(skip_report.skipped_conflict_count(), 2);
    assert_eq!(fs::read(&clean_path).unwrap(), b"before-clean");
    assert_eq!(fs::read(&modified_path).unwrap(), b"user-edited-externally");
    assert!(!deleted_path.exists());

    // OverwriteConflicting restores both conflicting files too.
    let force_report = store
        .execute_file_restore(&plan, ConflictPolicy::OverwriteConflicting)
        .expect("overwrite");
    assert_eq!(force_report.restored_count(), 3);
    assert_eq!(force_report.skipped_conflict_count(), 0);
    assert_eq!(fs::read(&modified_path).unwrap(), b"before-mod");
    assert_eq!(fs::read(&deleted_path).unwrap(), b"before-del");
}

#[test]
fn fork_rewind_and_blob_gc_preserve_and_reclaim_snapshot_blobs() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Root", "m", "/tmp")
        .expect("create");

    let f1 = dir.path().join("f1.txt");
    let f2 = dir.path().join("f2.txt");
    let s1 = write_staged_file(&dir, "p1", b"turn-1-pre");
    let s2 = write_staged_file(&dir, "p2", b"turn-2-pre");

    store
        .record_file_snapshots(
            "s1",
            "c1",
            &[FileChangeSnapshot {
                path: f1,
                existed: true,
                staged_pre_path: Some(s1),
                pre_size_bytes: Some(10),
                pre_mode: Some(0o644),
                oversized: false,
                post_sha256: sha256_hex(b"turn-1-post"),
            }],
        )
        .expect("record c1");
    store
        .append_message("s1", &Message::user("u1"))
        .expect("u1");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "edit", json!({}))]),
        )
        .expect("a1");

    store
        .record_file_snapshots(
            "s1",
            "c2",
            &[FileChangeSnapshot {
                path: f2,
                existed: true,
                staged_pre_path: Some(s2),
                pre_size_bytes: Some(10),
                pre_mode: Some(0o644),
                oversized: false,
                post_sha256: sha256_hex(b"turn-2-post"),
            }],
        )
        .expect("record c2");
    store
        .append_message("s1", &Message::user("u2"))
        .expect("u2");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c2", "edit", json!({}))]),
        )
        .expect("a2");

    // Fork after seq 1 (includes turn 1 snapshot only).
    let forked = store
        .fork_session("s1", ForkPoint::Seq(1))
        .expect("fork at seq 1");
    let forked_snaps = store.list_file_snapshots(&forked.id).expect("forked snaps");
    assert_eq!(forked_snaps.len(), 1);
    assert_eq!(forked_snaps[0].tool_call_id, "c1");

    // Orphan GC must keep both snapshot blobs while referenced.
    let gc_before = store.gc_orphan_blobs().expect("gc before");
    assert_eq!(gc_before.pruned_blobs, 0);

    // Rewinding s1 before turn 2 deletes c2 snapshot, making turn-2-pre blob orphanable.
    store
        .rewind("s1", RewindTarget::BeforeActiveUserTurn(1))
        .expect("rewind s1");
    assert_eq!(store.list_file_snapshots("s1").expect("list s1").len(), 1);
    let gc_after_rewind = store.gc_orphan_blobs().expect("gc after rewind");
    assert_eq!(gc_after_rewind.pruned_blobs, 1);

    // Pruning both sessions reclaims the remaining shared snapshot blob.
    store.set_updated_at("s1", 10).expect("age s1");
    store.set_updated_at(&forked.id, 10).expect("age forked");
    let prune = store
        .prune_sessions_at(
            &PrunePolicy {
                older_than_ms: Some(1),
                ..PrunePolicy::default()
            },
            1_000,
        )
        .expect("prune");
    assert_eq!(prune.pruned_sessions.len(), 2);
    assert_eq!(prune.pruned_blobs, 1);
}

fn write_staged_file(dir: &TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, bytes).expect("write staged file");
    path
}

fn staged_existing_snapshot(
    dir: &TempDir,
    path: &std::path::Path,
    stage_name: &str,
    pre_bytes: &[u8],
    pre_mode: u32,
    post_bytes: &[u8],
) -> FileChangeSnapshot {
    let staged = write_staged_file(dir, stage_name, pre_bytes);
    FileChangeSnapshot {
        path: path.to_path_buf(),
        existed: true,
        staged_pre_path: Some(staged),
        pre_size_bytes: Some(pre_bytes.len() as u64),
        pre_mode: Some(pre_mode),
        oversized: false,
        post_sha256: sha256_hex(post_bytes),
    }
}

fn new_file_snapshot(path: &std::path::Path, post_bytes: &[u8]) -> FileChangeSnapshot {
    FileChangeSnapshot {
        path: path.to_path_buf(),
        existed: false,
        staged_pre_path: None,
        pre_size_bytes: None,
        pre_mode: None,
        oversized: false,
        post_sha256: sha256_hex(post_bytes),
    }
}

fn oversized_snapshot(
    path: &std::path::Path,
    pre_size_bytes: u64,
    post_bytes: &[u8],
) -> FileChangeSnapshot {
    FileChangeSnapshot {
        path: path.to_path_buf(),
        existed: true,
        staged_pre_path: None,
        pre_size_bytes: Some(pre_size_bytes),
        pre_mode: Some(0o644),
        oversized: true,
        post_sha256: sha256_hex(post_bytes),
    }
}

fn assistant_with_tool_calls(calls: Vec<(&str, &str, serde_json::Value)>) -> Message {
    Message {
        role: Role::Assistant,
        content: calls
            .into_iter()
            .map(|(id, name, arguments)| ContentBlock::ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
                thought_signature: None,
            })
            .collect(),
    }
}

fn tool_result_message(call_id: &str, content: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            call_id: call_id.to_owned(),
            content: content.to_owned(),
            is_error: false,
        }],
    }
}
