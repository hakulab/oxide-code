use std::fs::{self, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use indoc::indoc;
use ox_protocol::plugin::FileChangeSnapshot;
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

use super::{
    ActiveTurnFileCounts, ConflictPolicy, MAX_SNAPSHOT_BYTES, RestoreConflict, RestoreOp,
    cleanup_staged_file_snapshots,
};
use crate::message::{ContentBlock, Message, Role};
use crate::session::schema::{CURRENT_SCHEMA_VERSION, sha256_hex};
use crate::session::{ForkPoint, PrunePolicy, RewindTarget, SessionStore};
use crate::test_support::TEST_MODEL;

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
            VALUES ('s1', 'Legacy', 'test-model', '/tmp', 1, 1);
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

    for index_name in [
        "idx_file_snapshots_session_turn",
        "idx_file_snapshots_session_tool_call",
        "idx_file_snapshots_pre_blob",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index_name],
                |row| row.get(0),
            )
            .expect("check index");
        assert_eq!(exists, 1, "missing expected index {index_name}");
    }
}

#[test]
fn mid_turn_ingestion_links_on_append_and_restores_edited_new_binary_and_oversized() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = SessionStore::open(&db_path).expect("open store");
    store
        .create_session("s1", "Demo", TEST_MODEL, dir.path().to_str().unwrap())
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
        staged_existing_snapshot(&edited, pre_edited, 0o750, post_edited),
        new_file_snapshot(&created, b"new file"),
        staged_existing_snapshot(&binary, &pre_binary, 0o600, post_binary),
        oversized_snapshot(&oversized, 12 * 1024 * 1024, b"small replacement"),
    ];

    assert_eq!(
        store
            .record_file_snapshots("s1", "call-1", &snapshots)
            .expect("record snapshots"),
        4
    );
    cleanup_staged_file_snapshots(&snapshots);

    let unpersisted_plan = store
        .plan_file_restore_for_unpersisted_turn("s1")
        .expect("plan unpersisted");
    assert_eq!(unpersisted_plan.entries.len(), 4);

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
            unlinked_count: 0,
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

struct RemoveFileOnDrop(PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        _ = fs::remove_file(&self.0);
    }
}

#[test]
fn rejects_invalid_staged_snapshot_paths_without_reading_or_unlinking() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", TEST_MODEL, "/tmp")
        .expect("create");

    let outside = dir.path().join("ox-snap-outside");
    fs::write(&outside, b"secret").expect("write outside");

    let mut bad_prefix_file = tempfile::Builder::new()
        .prefix("not-a-snapshot-file-ox-test-")
        .tempfile()
        .expect("create bad prefix temp");
    bad_prefix_file
        .write_all(b"keep-me")
        .expect("write bad prefix");
    bad_prefix_file.flush().expect("flush bad prefix");
    let bad_prefix_guard = RemoveFileOnDrop(
        bad_prefix_file
            .into_temp_path()
            .keep()
            .expect("keep bad prefix"),
    );
    let bad_prefix = bad_prefix_guard.0.clone();

    let link_target = dir.path().join("target.txt");
    fs::write(&link_target, b"target").expect("write target");
    let symlink_placeholder = tempfile::Builder::new()
        .prefix("ox-snap-symlink-")
        .tempfile()
        .expect("reserve unique symlink path");
    let symlink_path = symlink_placeholder.path().to_path_buf();
    drop(symlink_placeholder);
    symlink(&link_target, &symlink_path).expect("create symlink");
    let _symlink_guard = RemoveFileOnDrop(symlink_path.clone());

    let huge_temp = tempfile::Builder::new()
        .prefix("ox-snap-")
        .tempfile()
        .expect("create huge temp");
    huge_temp
        .as_file()
        .set_len(MAX_SNAPSHOT_BYTES + 1)
        .expect("set_len");
    let huge_path = huge_temp.into_temp_path().keep().expect("keep huge");
    let _huge_guard = RemoveFileOnDrop(huge_path.clone());

    let snapshots = vec![
        FileChangeSnapshot {
            path: dir.path().join("a.txt"),
            existed: true,
            staged_pre_path: Some(outside.clone()),
            pre_size_bytes: Some(6),
            pre_mode: Some(0o644),
            oversized: false,
            post_sha256: sha256_hex(b"x"),
        },
        FileChangeSnapshot {
            path: dir.path().join("b.txt"),
            existed: true,
            staged_pre_path: Some(bad_prefix.clone()),
            pre_size_bytes: Some(7),
            pre_mode: Some(0o644),
            oversized: false,
            post_sha256: sha256_hex(b"x"),
        },
        FileChangeSnapshot {
            path: dir.path().join("c.txt"),
            existed: true,
            staged_pre_path: Some(symlink_path.clone()),
            pre_size_bytes: Some(6),
            pre_mode: Some(0o644),
            oversized: false,
            post_sha256: sha256_hex(b"x"),
        },
        FileChangeSnapshot {
            path: dir.path().join("d.txt"),
            existed: true,
            staged_pre_path: Some(huge_path.clone()),
            pre_size_bytes: Some(MAX_SNAPSHOT_BYTES + 1),
            pre_mode: Some(0o644),
            oversized: false,
            post_sha256: sha256_hex(b"x"),
        },
    ];

    let inserted = store
        .record_file_snapshots("s1", "c1", &snapshots)
        .expect("record");
    assert_eq!(inserted, 0);

    cleanup_staged_file_snapshots(&snapshots);
    assert!(outside.exists(), "outside path must not be unlinked");
    assert!(bad_prefix.exists(), "bad prefix path must not be unlinked");
    assert!(
        symlink_path.symlink_metadata().is_ok(),
        "symlink must not be unlinked"
    );
    assert!(!huge_path.exists(), "valid temp file must be unlinked");
}

#[test]
fn coalesces_multiple_edits_and_deleted_then_recreated_paths() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", TEST_MODEL, "/tmp")
        .expect("create");

    let file = dir.path().join("multi.txt");
    fs::write(&file, b"v2").expect("write v2");

    let s1 = vec![staged_existing_snapshot(&file, b"v0", 0o644, b"v1")];
    store
        .record_file_snapshots("s1", "c1", &s1)
        .expect("record c1");
    cleanup_staged_file_snapshots(&s1);
    store
        .append_message("s1", &Message::user("turn 1"))
        .expect("u1");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "edit", json!({}))]),
        )
        .expect("a1");

    store
        .record_file_snapshots("s1", "c2", &[new_file_snapshot(&file, b"v2")])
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
    assert_eq!(counts.cumulative_from, vec![1, 1]);

    let plan_t0 = store
        .plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(0))
        .expect("plan t0");
    assert_eq!(plan_t0.entries.len(), 1);
    assert!(!plan_t0.has_conflicts());
    assert!(matches!(
        plan_t0.entries[0].op,
        RestoreOp::RestoreContent { .. }
    ));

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
fn detects_external_modifications_deletions_and_non_regular_files() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", TEST_MODEL, "/tmp")
        .expect("create");

    let modified_path = dir.path().join("mod.txt");
    let deleted_path = dir.path().join("del.txt");
    let clean_path = dir.path().join("clean.txt");
    let replaced_dir = dir.path().join("became-dir");

    fs::write(&modified_path, b"user-edited-externally").expect("write mod");
    fs::write(&clean_path, b"after").expect("write clean");
    fs::create_dir(&replaced_dir).expect("create dir");

    let snaps = vec![
        staged_existing_snapshot(&modified_path, b"before-mod", 0o644, b"after-mod"),
        staged_existing_snapshot(&deleted_path, b"before-del", 0o644, b"after-del"),
        staged_existing_snapshot(&clean_path, b"before-clean", 0o644, b"after"),
        staged_existing_snapshot(&replaced_dir, b"before-dir", 0o644, b"after-dir"),
    ];
    store
        .record_file_snapshots("s1", "c1", &snaps)
        .expect("record");
    cleanup_staged_file_snapshots(&snaps);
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
    assert_eq!(plan.conflict_count(), 3);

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
    let dir_entry = plan
        .entries
        .iter()
        .find(|e| e.path == replaced_dir)
        .unwrap();
    assert_eq!(dir_entry.conflict, Some(RestoreConflict::NotRegularFile));

    let skip_report = store
        .execute_file_restore(&plan, ConflictPolicy::SkipConflicting)
        .expect("skip");
    assert_eq!(skip_report.restored_count(), 1);
    assert_eq!(skip_report.skipped_conflict_count(), 3);
    assert_eq!(fs::read(&clean_path).unwrap(), b"before-clean");
    assert_eq!(fs::read(&modified_path).unwrap(), b"user-edited-externally");
    assert!(!deleted_path.exists());

    let force_report = store
        .execute_file_restore(&plan, ConflictPolicy::OverwriteConflicting)
        .expect("overwrite");
    assert_eq!(force_report.restored_count(), 3);
    assert_eq!(force_report.failed_count(), 1);
    assert_eq!(fs::read(&modified_path).unwrap(), b"before-mod");
    assert_eq!(fs::read(&deleted_path).unwrap(), b"before-del");
}

#[test]
fn reports_not_regular_file_conflict_when_workspace_file_is_replaced_by_symlink() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Demo", TEST_MODEL, "/tmp")
        .expect("create");

    let target = dir.path().join("target.txt");
    fs::write(&target, b"after").expect("write matching target contents");
    let replaced_link = dir.path().join("replaced-by-link.txt");
    symlink(&target, &replaced_link).expect("create symlink");

    let snaps = vec![staged_existing_snapshot(
        &replaced_link,
        b"before",
        0o644,
        b"after",
    )];
    store
        .record_file_snapshots("s1", "c1", &snaps)
        .expect("record");
    cleanup_staged_file_snapshots(&snaps);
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

    assert_eq!(plan.entries.len(), 1);
    assert_eq!(
        plan.entries[0].conflict,
        Some(RestoreConflict::NotRegularFile)
    );
}

#[test]
fn counts_compaction_boundaries_unlinked_snapshots_and_exclusive_rewind_targets() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Compacted", TEST_MODEL, "/tmp")
        .expect("create");

    let old_file = dir.path().join("old.rs");
    let active_file = dir.path().join("active.rs");
    let unlinked_file = dir.path().join("unlinked.rs");
    fs::write(&active_file, b"v1").expect("write active");

    store
        .record_file_snapshots("s1", "c0", &[new_file_snapshot(&old_file, b"old")])
        .expect("record c0");
    let u0 = store
        .append_message("s1", &Message::user("turn 0"))
        .expect("u0");
    let a0 = store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c0", "write", json!({}))]),
        )
        .expect("a0");

    store
        .record_compaction(
            "s1",
            a0.seq,
            "<compaction-summary>s</compaction-summary>",
            "manual",
        )
        .expect("compact");

    store
        .record_file_snapshots("s1", "c1", &[new_file_snapshot(&active_file, b"v1")])
        .expect("record c1");
    store
        .append_message("s1", &Message::user("turn 1"))
        .expect("u1");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "write", json!({}))]),
        )
        .expect("a1");

    store
        .record_file_snapshots("s1", "c2", &[new_file_snapshot(&unlinked_file, b"u")])
        .expect("record unlinked");

    let counts = store.active_turn_file_change_counts("s1").expect("counts");
    assert_eq!(
        counts,
        ActiveTurnFileCounts {
            per_turn: vec![1],
            cumulative_from: vec![2],
            unlinked_count: 1,
        }
    );

    // AfterUserTurn(0) and Message(u0.id) use strict `>` (`delete_target = false`).
    let plan_after = store
        .plan_file_restore("s1", RewindTarget::AfterUserTurn(0))
        .expect("plan after u0");
    assert_eq!(plan_after.entries.len(), 3);
    let plan_msg = store
        .plan_file_restore("s1", RewindTarget::Message(u0.id))
        .expect("plan after msg");
    assert_eq!(plan_msg.entries.len(), 3);

    assert_eq!(
        store
            .discard_unlinked_file_snapshots("s1")
            .expect("discard unlinked"),
        1
    );
    let counts_after = store
        .active_turn_file_change_counts("s1")
        .expect("counts after");
    assert_eq!(counts_after.unlinked_count, 0);
    assert_eq!(counts_after.cumulative_from, vec![1]);
}

#[test]
fn fork_rewind_and_blob_gc_preserve_and_reclaim_snapshot_blobs() {
    let dir = tempdir().expect("tempdir");
    let store = SessionStore::open_in_memory().expect("open");
    store
        .create_session("s1", "Root", TEST_MODEL, "/tmp")
        .expect("create");

    let f1 = dir.path().join("f1.txt");
    let f2 = dir.path().join("f2.txt");

    let s1 = vec![staged_existing_snapshot(
        &f1,
        b"turn-1-pre",
        0o644,
        b"turn-1-post",
    )];
    store
        .record_file_snapshots("s1", "c1", &s1)
        .expect("record c1");
    cleanup_staged_file_snapshots(&s1);
    store
        .append_message("s1", &Message::user("u1"))
        .expect("u1");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c1", "edit", json!({}))]),
        )
        .expect("a1");

    let s2 = vec![staged_existing_snapshot(
        &f2,
        b"turn-2-pre",
        0o644,
        b"turn-2-post",
    )];
    store
        .record_file_snapshots("s1", "c2", &s2)
        .expect("record c2");
    cleanup_staged_file_snapshots(&s2);
    store
        .append_message("s1", &Message::user("u2"))
        .expect("u2");
    store
        .append_message(
            "s1",
            &assistant_with_tool_calls(vec![("c2", "edit", json!({}))]),
        )
        .expect("a2");

    let forked = store
        .fork_session("s1", ForkPoint::Seq(1))
        .expect("fork at seq 1");
    let forked_snaps = store.list_file_snapshots(&forked.id).expect("forked snaps");
    assert_eq!(forked_snaps.len(), 1);
    assert_eq!(forked_snaps[0].tool_call_id, "c1");

    let gc_before = store.gc_orphan_blobs().expect("gc before");
    assert_eq!(gc_before.pruned_blobs, 0);

    store
        .rewind("s1", RewindTarget::BeforeActiveUserTurn(1))
        .expect("rewind s1");
    assert_eq!(store.list_file_snapshots("s1").expect("list s1").len(), 1);
    let gc_after_rewind = store.gc_orphan_blobs().expect("gc after rewind");
    assert_eq!(gc_after_rewind.pruned_blobs, 1);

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

fn staged_existing_snapshot(
    path: &Path,
    pre_bytes: &[u8],
    pre_mode: u32,
    post_bytes: &[u8],
) -> FileChangeSnapshot {
    let staged = write_staged_file(pre_bytes);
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

fn write_staged_file(bytes: &[u8]) -> PathBuf {
    let mut temp = tempfile::Builder::new()
        .prefix("ox-snap-")
        .tempfile()
        .expect("create staged temp");
    temp.write_all(bytes).expect("write staged bytes");
    temp.flush().expect("flush staged");
    temp.into_temp_path().keep().expect("keep staged")
}

fn new_file_snapshot(path: &Path, post_bytes: &[u8]) -> FileChangeSnapshot {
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

fn oversized_snapshot(path: &Path, pre_size_bytes: u64, post_bytes: &[u8]) -> FileChangeSnapshot {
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
    Message::new(
        Role::Assistant,
        calls
            .into_iter()
            .map(|(id, name, arguments)| ContentBlock::ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
                thought_signature: None,
            })
            .collect(),
    )
}

fn tool_result_message(call_id: &str, content: &str) -> Message {
    Message::new(
        Role::User,
        vec![ContentBlock::ToolResult {
            call_id: call_id.to_owned(),
            content: content.to_owned(),
            is_error: false,
        }],
    )
}
