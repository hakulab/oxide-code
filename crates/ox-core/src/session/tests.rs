use std::collections::HashSet;

use indoc::indoc;
use tempfile::tempdir;

use super::schema::{CURRENT_SCHEMA_VERSION, sha256_hex};
use super::*;
use crate::test_support::TEST_MODEL;

#[test]
fn create_get_and_update_session() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let created = store
        .create_session("session-1", "Initial title", TEST_MODEL, "/tmp/work")
        .expect("create session");

    assert_eq!(created.id, "session-1");
    assert_eq!(created.title, "Initial title");
    assert_eq!(created.model, TEST_MODEL);
    assert_eq!(created.working_dir, "/tmp/work");

    let fetched = store
        .get_session("session-1")
        .expect("get session")
        .expect("session exists");
    assert_eq!(fetched, created);

    store
        .update_title("session-1", "Renamed title")
        .expect("update title");
    let updated = store
        .get_session("session-1")
        .expect("get updated session")
        .expect("session exists");
    assert_eq!(updated.title, "Renamed title");
    assert!(updated.updated_at >= created.updated_at);
}

#[test]
fn list_sessions_orders_by_updated_at_desc() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-a", "First", "model-a", "/work")
        .expect("create session-a");
    store
        .create_session("session-b", "Second", "model-b", "/work")
        .expect("create session-b");

    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 100 WHERE id = 'session-a'",
            [],
        )
        .expect("set session-a updated_at");
    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 200 WHERE id = 'session-b'",
            [],
        )
        .expect("set session-b updated_at");

    let sessions = store
        .list_sessions(SessionArchiveFilter::Active)
        .expect("list sessions");
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["session-b", "session-a"]);
}

#[test]
fn list_session_summaries_returns_counts_and_recency_order() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-empty", "Empty Session", "model-a", "/work/a")
        .expect("create empty");
    store
        .create_session("s-busy", "Busy Session", "model-b", "/work/b")
        .expect("create busy");
    store
        .append_message("s-busy", &Message::user("hello"))
        .expect("append u1");
    store
        .append_message("s-busy", &Message::assistant("world"))
        .expect("append a1");
    store
        .record_compaction(
            "s-busy",
            0,
            "<compaction-summary>S</compaction-summary>",
            "manual",
        )
        .expect("record compaction");

    let summaries = store
        .list_session_summaries(SessionArchiveFilter::Active)
        .expect("list summaries");
    assert_eq!(summaries.len(), 2);
    let busy = summaries.iter().find(|s| s.id == "s-busy").expect("busy");
    assert_eq!(busy.title, "Busy Session");
    assert_eq!(busy.model, "model-b");
    assert_eq!(busy.working_dir, "/work/b");
    assert_eq!(busy.message_count, 2);
    assert_eq!(busy.compaction_count, 1);

    let empty = summaries.iter().find(|s| s.id == "s-empty").expect("empty");
    assert_eq!(empty.message_count, 0);
    assert_eq!(empty.compaction_count, 0);
}

#[test]
fn append_and_load_messages_preserves_order_and_blocks() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Chat", "model-a", "/work")
        .expect("create session");

    let msg_0 = Message::user("Read Cargo.toml");
    let msg_1 = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::Reasoning {
                text: "Inspecting manifest".into(),
                signature: Some("sig-1".into()),
            },
            ContentBlock::ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({ "path": "Cargo.toml" }),
                thought_signature: None,
            },
        ],
    );
    let msg_2 = Message::new(
        Role::User,
        vec![ContentBlock::ToolResult {
            call_id: "call-1".into(),
            content: "[workspace]".into(),
            is_error: false,
        }],
    );

    let s0 = store
        .append_message("session-1", &msg_0)
        .expect("append msg 0");
    let s1 = store
        .append_message("session-1", &msg_1)
        .expect("append msg 1");
    let s2 = store
        .append_message("session-1", &msg_2)
        .expect("append msg 2");

    assert_eq!(s0.seq, 0);
    assert_eq!(s1.seq, 1);
    assert_eq!(s2.seq, 2);

    let loaded = store.load_messages("session-1").expect("load messages");
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[0].message, msg_0);
    assert_eq!(loaded[1].message, msg_1);
    assert_eq!(loaded[2].message, msg_2);
}

#[test]
fn delete_session_cascades_messages() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Temp", "model-a", "/work")
        .expect("create session");
    store
        .append_message("session-1", &Message::user("hello"))
        .expect("append message");

    assert!(store.delete_session("session-1").expect("delete session"));
    assert!(!store.delete_session("session-1").expect("delete missing"));
    assert!(
        store
            .get_session("session-1")
            .expect("get session")
            .is_none()
    );
    assert_eq!(
        store.load_messages("session-1").expect("load messages"),
        Vec::new()
    );
}

#[test]
fn missing_session_returns_not_found() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");

    assert!(store.get_session("missing").expect("get missing").is_none());

    let title_err = store
        .update_title("missing", "New")
        .expect_err("update missing title");
    assert!(matches!(title_err, SessionError::NotFound { id } if id == "missing"));

    let append_err = store
        .append_message("missing", &Message::user("hi"))
        .expect_err("append to missing session");
    assert!(matches!(append_err, SessionError::NotFound { id } if id == "missing"));
}

#[test]
fn file_store_persists_across_reopen_and_migrations_are_idempotent() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("nested").join("sessions.db");

    {
        let store = SessionStore::open(&db_path).expect("open file store");
        store
            .create_session("session-1", "Persistent", "model-a", "/work")
            .expect("create session");
        store
            .append_message("session-1", &Message::user("persisted message"))
            .expect("append message");
    }

    let reopened = SessionStore::open(&db_path).expect("reopen file store");
    let journal_mode: String = reopened
        .conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .expect("read journal_mode");
    assert_eq!(journal_mode, "wal");

    let version: u32 = reopened
        .conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);

    let session = reopened
        .get_session("session-1")
        .expect("get session")
        .expect("session persisted");
    assert_eq!(session.title, "Persistent");

    let messages = reopened.load_messages("session-1").expect("load messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message, Message::user("persisted message"));
}

#[test]
fn open_rejects_future_schema_version() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("sessions.db");

    {
        let store = SessionStore::open(&db_path).expect("open file store");
        store
            .conn
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .expect("bump user_version");
    }

    let err = SessionStore::open(&db_path).expect_err("future schema version should fail");
    assert!(matches!(
        err,
        SessionError::UnsupportedSchemaVersion {
            version,
            max_supported,
        } if version == CURRENT_SCHEMA_VERSION + 1 && max_supported == CURRENT_SCHEMA_VERSION
    ));
}

#[test]
fn load_messages_rejects_corrupt_role_and_json() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Corrupt role", "model-a", "/work")
        .expect("create session-1");
    store
        .conn
        .execute(
            indoc! {"
                INSERT INTO messages (session_id, seq, role, content, created_at)
                VALUES ('session-1', 0, 'system', '[]', 1)
            "},
            [],
        )
        .expect("insert invalid role");

    let role_err = store
        .load_messages("session-1")
        .expect_err("reject unknown role");
    assert!(matches!(role_err, SessionError::InvalidRole { role } if role == "system"));

    store
        .create_session("session-2", "Corrupt json", "model-a", "/work")
        .expect("create session-2");
    store
        .conn
        .execute(
            indoc! {"
                INSERT INTO messages (session_id, seq, role, content, created_at)
                VALUES ('session-2', 0, 'user', '{not-json', 1)
            "},
            [],
        )
        .expect("insert invalid json");

    let json_err = store
        .load_messages("session-2")
        .expect_err("reject corrupt json");
    assert!(matches!(json_err, SessionError::Json(_)));
}

#[test]
fn open_errors_when_parent_cannot_be_created() {
    let dir = tempdir().expect("create tempdir");
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, b"file").expect("create blocking file");

    let db_path = blocker.join("sessions.db");
    let err = SessionStore::open(&db_path).expect_err("parent is a regular file");
    assert!(matches!(err, SessionError::Io { .. }));
}

#[test]
fn is_user_turn_excludes_tool_result_only_and_assistant_messages() {
    assert!(is_user_turn(&Message::user("hello")));
    assert!(!is_user_turn(&Message::assistant("hi")));
    assert!(!is_user_turn(&Message::new(Role::User, Vec::new())));
    assert!(!is_user_turn(&Message::new(
        Role::User,
        vec![ContentBlock::ToolResult {
            call_id: "call-1".into(),
            content: "ok".into(),
            is_error: false,
        }],
    )));
    assert!(is_user_turn(&Message::new(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                call_id: "call-1".into(),
                content: "ok".into(),
                is_error: false,
            },
            ContentBlock::Text {
                text: "follow up".into(),
            },
        ],
    )));
}

#[test]
fn rewind_to_message_deletes_subsequent_rows_and_preserves_seq_order() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Chat", "model-a", "/work")
        .expect("create session-1");
    store
        .create_session("session-2", "Other", "model-a", "/work")
        .expect("create session-2");

    let m0 = store
        .append_message("session-1", &Message::user("turn 0"))
        .expect("append m0");
    let m1 = store
        .append_message("session-1", &Message::assistant("reply 0"))
        .expect("append m1");
    let _m2 = store
        .append_message("session-1", &Message::user("turn 1"))
        .expect("append m2");
    let other = store
        .append_message("session-2", &Message::user("other"))
        .expect("append other");

    let deleted = store
        .rewind("session-1", RewindTarget::Message(m1.id))
        .expect("rewind to m1");
    assert_eq!(deleted, 1);

    let noop = store
        .rewind("session-1", RewindTarget::Message(m1.id))
        .expect("rewind to last message is a no-op");
    assert_eq!(noop, 0);

    let remaining = store.load_messages("session-1").expect("load messages");
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].id, m0.id);
    assert_eq!(remaining[1].id, m1.id);

    let next = store
        .append_message("session-1", &Message::user("new turn 1"))
        .expect("append after rewind");
    assert_eq!(next.seq, 2);

    let missing_session = store
        .rewind("missing", RewindTarget::Message(m0.id))
        .expect_err("missing session");
    assert!(matches!(missing_session, SessionError::NotFound { id } if id == "missing"));

    let wrong_session = store
        .rewind("session-1", RewindTarget::Message(other.id))
        .expect_err("message belongs to another session");
    assert!(matches!(
        wrong_session,
        SessionError::MessageNotFound {
            session_id,
            message_id,
        } if session_id == "session-1" && message_id == other.id
    ));
}

#[test]
fn rewind_to_user_turn_skips_tool_results_and_validates_bounds() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Chat", "model-a", "/work")
        .expect("create session-1");

    store
        .append_message("session-1", &Message::user("turn 0"))
        .expect("append turn 0");
    store
        .append_message("session-1", &Message::assistant("tool call"))
        .expect("append tool call");
    store
        .append_message(
            "session-1",
            &Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    call_id: "call-1".into(),
                    content: "tool output".into(),
                    is_error: false,
                }],
            ),
        )
        .expect("append tool result");
    store
        .append_message("session-1", &Message::assistant("reply 0"))
        .expect("append reply 0");
    store
        .append_message("session-1", &Message::user("turn 1"))
        .expect("append turn 1");
    store
        .append_message("session-1", &Message::assistant("reply 1"))
        .expect("append reply 1");

    let deleted = store
        .rewind("session-1", RewindTarget::AfterUserTurn(1))
        .expect("rewind to turn 1");
    assert_eq!(deleted, 1);
    let after_turn_1 = store.load_messages("session-1").expect("load messages");
    assert_eq!(after_turn_1.len(), 5);
    assert_eq!(after_turn_1[4].message, Message::user("turn 1"));

    let deleted_zero = store
        .rewind("session-1", RewindTarget::AfterUserTurn(0))
        .expect("rewind to turn 0");
    assert_eq!(deleted_zero, 4);
    let after_turn_0 = store.load_messages("session-1").expect("load messages");
    assert_eq!(after_turn_0.len(), 1);
    assert_eq!(after_turn_0[0].message, Message::user("turn 0"));

    let next = store
        .append_message("session-1", &Message::assistant("new reply 0"))
        .expect("append after rewind");
    assert_eq!(next.seq, 1);
    let sequences: Vec<i64> = store
        .load_messages("session-1")
        .expect("load messages")
        .into_iter()
        .map(|msg| msg.seq)
        .collect();
    assert_eq!(sequences, vec![0, 1]);

    let oob = store
        .rewind("session-1", RewindTarget::AfterUserTurn(1))
        .expect_err("turn index out of bounds");
    assert!(matches!(
        oob,
        SessionError::InvalidRewindTarget {
            session_id,
            user_turn_index: 1,
            available_turns: 1,
        } if session_id == "session-1"
    ));

    let missing = store
        .rewind("missing", RewindTarget::AfterUserTurn(0))
        .expect_err("missing session");
    assert!(matches!(missing, SessionError::NotFound { id } if id == "missing"));
}

#[test]
fn rewind_before_user_turn_preserves_prior_reply_and_clears_on_zero() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Chat", "model-a", "/work")
        .expect("create session-1");

    store
        .append_message("session-1", &Message::user("turn 0"))
        .expect("append turn 0");
    store
        .append_message("session-1", &Message::assistant("reply 0"))
        .expect("append reply 0");
    store
        .append_message("session-1", &Message::user("turn 1"))
        .expect("append turn 1");
    store
        .append_message("session-1", &Message::assistant("reply 1"))
        .expect("append reply 1");

    let deleted = store
        .rewind("session-1", RewindTarget::BeforeUserTurn(1))
        .expect("rewind before turn 1");
    assert_eq!(deleted, 2);
    let remaining: Vec<Message> = store
        .load_messages("session-1")
        .expect("load after turn 1 rewind")
        .into_iter()
        .map(|msg| msg.message)
        .collect();
    assert_eq!(
        remaining,
        vec![Message::user("turn 0"), Message::assistant("reply 0")]
    );

    let cleared = store
        .rewind("session-1", RewindTarget::BeforeUserTurn(0))
        .expect("rewind before turn 0");
    assert_eq!(cleared, 2);
    assert_eq!(
        store
            .load_messages("session-1")
            .expect("load after turn 0 rewind")
            .len(),
        0
    );
}

#[test]
fn rewind_compaction_boundary_retains_inclusive_and_drops_exclusive() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-c", "Compacted", "model-a", "/work")
        .expect("create session-c");

    let m0 = store
        .append_message("session-c", &Message::user("turn 0"))
        .expect("append m0");
    let m1 = store
        .append_message("session-c", &Message::assistant("reply 0"))
        .expect("append m1");
    let _m2 = store
        .append_message("session-c", &Message::user("turn 1"))
        .expect("append m2");
    let _m3 = store
        .append_message("session-c", &Message::assistant("reply 1"))
        .expect("append m3");

    store
        .record_compaction("session-c", m1.seq, "summary up to 1", "manual")
        .expect("record compaction at seq 1");

    store
        .rewind("session-c", RewindTarget::Message(m1.id))
        .expect("inclusive rewind to m1");
    let retained = store
        .latest_compaction("session-c")
        .expect("query compaction after rewind to message")
        .expect("compaction at target_seq must be retained");
    assert_eq!(retained.up_to_seq, m1.seq);

    store
        .record_compaction("session-c", m0.seq, "summary up to 0", "manual")
        .expect("record compaction at seq 0");
    store
        .rewind("session-c", RewindTarget::AfterUserTurn(0))
        .expect("inclusive rewind to user turn 0");
    let retained_turn = store
        .latest_compaction("session-c")
        .expect("query compaction after rewind after user turn")
        .expect("compaction at turn 0 seq must be retained");
    assert_eq!(retained_turn.up_to_seq, m0.seq);

    store
        .rewind("session-c", RewindTarget::BeforeUserTurn(0))
        .expect("exclusive rewind before user turn 0");
    assert_eq!(
        store
            .latest_compaction("session-c")
            .expect("query compaction after rewind before user turn"),
        None
    );
}

#[test]
fn active_user_turn_rewind_and_fork_preserve_compaction_boundary() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-active", "Compacted", "model-a", "/work")
        .expect("create session-active");
    store
        .append_message("session-active", &Message::user("u0"))
        .expect("append u0");
    store
        .append_message("session-active", &Message::assistant("a0"))
        .expect("append a0");
    store
        .append_message("session-active", &Message::user("u1"))
        .expect("append u1");
    let a1 = store
        .append_message("session-active", &Message::assistant("a1"))
        .expect("append a1");
    let compaction = store
        .record_compaction("session-active", a1.seq, "Archived u0..a1", "manual")
        .expect("record compaction");
    let expected_summary = compaction.to_summary_message();
    store
        .append_message("session-active", &Message::user("u2"))
        .expect("append u2");
    store
        .append_message("session-active", &Message::assistant("a2"))
        .expect("append a2");
    store
        .append_message("session-active", &Message::user("u3"))
        .expect("append u3");
    store
        .append_message("session-active", &Message::assistant("a3"))
        .expect("append a3");

    let forked = store
        .fork_session("session-active", ForkPoint::ActiveUserTurn(0))
        .expect("fork at active turn 0");

    assert_eq!(
        store
            .load_active_messages(&forked.id)
            .expect("load forked active"),
        vec![expected_summary.clone(), Message::user("u2")]
    );
    assert_eq!(
        store
            .latest_compaction(&forked.id)
            .expect("query forked compaction")
            .map(|c| c.up_to_seq),
        Some(a1.seq)
    );

    let deleted = store
        .rewind("session-active", RewindTarget::BeforeActiveUserTurn(1))
        .expect("rewind before active turn 1");

    assert_eq!(deleted, 2);
    assert_eq!(
        store
            .load_active_messages("session-active")
            .expect("load rewound active"),
        vec![
            expected_summary,
            Message::user("u2"),
            Message::assistant("a2")
        ]
    );
    assert_eq!(
        store
            .latest_compaction("session-active")
            .expect("query retained compaction")
            .map(|c| c.up_to_seq),
        Some(a1.seq)
    );
}

#[test]
fn append_message_deduplicates_blobs_and_hydrates_round_trip() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Images", "model-a", "/work")
        .expect("create session-1");

    let raw_bytes = b"\x89PNG\r\n\x1a\nhello-image";
    let encoded = BASE64_STANDARD.encode(raw_bytes);
    let expected_sha = sha256_hex(raw_bytes);

    let msg = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "Describe this".into(),
            },
            ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("shot.png".into()),
                source: AttachmentSource::Base64 {
                    data: encoded.clone(),
                },
            },
        ],
    );

    let first = store
        .append_message("session-1", &msg)
        .expect("append first attachment");
    let second = store
        .append_message("session-1", &msg)
        .expect("append duplicate attachment");

    let expected_block = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::BlobRef {
            sha256: expected_sha.clone(),
            size_bytes: u64::try_from(raw_bytes.len()).expect("len fits u64"),
        },
    };
    assert_eq!(first.message.content[1], expected_block);
    assert_eq!(second.message.content[1], expected_block);

    let blob_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .expect("count blobs");
    assert_eq!(blob_count, 1);

    assert_eq!(
        store.get_blob(&expected_sha).expect("get existing blob"),
        Some(raw_bytes.to_vec())
    );
    assert_eq!(store.get_blob("missing").expect("get missing blob"), None);

    let loaded = store.load_messages("session-1").expect("load messages");
    assert_eq!(loaded[0].message.content[1], expected_block);

    let hydrated = store
        .hydrate_message(&loaded[0].message)
        .expect("hydrate message");
    assert_eq!(hydrated, msg);
}

#[test]
fn hydrate_message_errors_on_missing_blob() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let msg = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: None,
            source: AttachmentSource::BlobRef {
                sha256: "deadbeef".into(),
                size_bytes: 12,
            },
        }],
    );

    let err = store
        .hydrate_message(&msg)
        .expect_err("missing blob should fail");
    assert!(matches!(err, SessionError::BlobNotFound { sha256 } if sha256 == "deadbeef"));
}

#[test]
fn append_message_rejects_invalid_base64_attachment() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("session-1", "Bad base64", "model-a", "/work")
        .expect("create session-1");

    let msg = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: None,
            source: AttachmentSource::Base64 {
                data: "not valid base64!!!".into(),
            },
        }],
    );

    let err = store
        .append_message("session-1", &msg)
        .expect_err("invalid base64 should fail");
    assert!(matches!(err, SessionError::InvalidBase64(_)));
    assert_eq!(
        store.load_messages("session-1").expect("load messages"),
        Vec::new()
    );
}

#[test]
fn fork_session_copies_metadata_messages_and_shares_blobs() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-1", "Original", TEST_MODEL, "/work")
        .expect("create parent");

    let raw_bytes = b"\x89PNG\r\n\x1a\nfork-blob";
    let payload = BASE64_STANDARD.encode(raw_bytes);
    let msg_0 = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "turn 0".into(),
            },
            ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("img.png".into()),
                source: AttachmentSource::Base64 { data: payload },
            },
        ],
    );
    let msg_1 = Message::assistant("reply 0");
    let msg_2 = Message::user("turn 1");

    store.append_message("parent-1", &msg_0).expect("append m0");
    store.append_message("parent-1", &msg_1).expect("append m1");
    store.append_message("parent-1", &msg_2).expect("append m2");

    let full_fork = store
        .fork_session("parent-1", ForkPoint::Head)
        .expect("full fork");
    let full_fork_id = full_fork.id;
    assert_ne!(full_fork_id, "parent-1");
    let full_meta = store
        .get_session(&full_fork_id)
        .expect("get full fork")
        .expect("full fork exists");
    assert_eq!(full_meta.title, "Original");
    assert_eq!(full_meta.model, TEST_MODEL);
    assert_eq!(full_meta.working_dir, "/work");
    assert_eq!(full_meta.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(full_meta.forked_from_seq, Some(2));

    let full_msgs = store
        .load_messages(&full_fork_id)
        .expect("load full fork messages");
    assert_eq!(full_msgs.len(), 3);
    assert_eq!(full_msgs[0].seq, 0);
    assert_eq!(full_msgs[1].seq, 1);
    assert_eq!(full_msgs[2].seq, 2);
    let hydrated = store
        .hydrate_message(&full_msgs[0].message)
        .expect("hydrate forked attachment");
    assert_eq!(hydrated, msg_0);

    let blob_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .expect("count blobs");
    assert_eq!(blob_count, 1);
}

#[test]
fn fork_session_partial_fork_diverges_and_rejects_missing_source() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-1", "Original", TEST_MODEL, "/work")
        .expect("create parent");

    let msg_0 = Message::user("turn 0");
    let msg_1 = Message::assistant("reply 0");
    let msg_2 = Message::user("turn 1");
    store.append_message("parent-1", &msg_0).expect("append m0");
    store.append_message("parent-1", &msg_1).expect("append m1");
    store.append_message("parent-1", &msg_2).expect("append m2");

    let partial_fork = store
        .fork_session("parent-1", ForkPoint::Seq(1))
        .expect("partial fork at seq 1");
    assert_ne!(partial_fork.id, "parent-1");
    assert_eq!(partial_fork.title, "Original");
    assert_eq!(partial_fork.model, TEST_MODEL);
    assert_eq!(partial_fork.working_dir, "/work");
    assert_eq!(partial_fork.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(partial_fork.forked_from_seq, Some(1));

    let partial_meta = store
        .get_session(&partial_fork.id)
        .expect("get partial fork")
        .expect("partial fork exists");
    assert_eq!(partial_meta, partial_fork);

    let partial_msgs = store
        .load_messages(&partial_fork.id)
        .expect("load partial fork messages");
    assert_eq!(partial_msgs.len(), 2);
    assert_eq!(partial_msgs[1].message, msg_1);

    // Appending to the fork does not affect the parent.
    store
        .append_message(&partial_fork.id, &Message::user("diverged"))
        .expect("append to fork");
    assert_eq!(
        store.load_messages("parent-1").expect("load parent").len(),
        3
    );
    assert_eq!(
        store
            .load_messages(&partial_fork.id)
            .expect("load fork")
            .len(),
        3
    );

    let missing = store
        .fork_session("missing", ForkPoint::Seq(1))
        .expect_err("missing source must fail");
    assert!(matches!(missing, SessionError::NotFound { id } if id == "missing"));
}

#[test]
fn fork_session_handles_empty_source_and_missing_source() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("empty-parent", "Empty", "model-a", "/work")
        .expect("create empty parent");

    let forked_id = store
        .fork_session("empty-parent", ForkPoint::Head)
        .expect("fork empty session")
        .id;
    let meta = store
        .get_session(&forked_id)
        .expect("get fork")
        .expect("fork exists");
    assert_eq!(meta.parent_session_id.as_deref(), Some("empty-parent"));
    assert_eq!(meta.forked_from_seq, None);
    assert_eq!(
        store.load_messages(&forked_id).expect("load messages"),
        Vec::new()
    );

    let err = store
        .fork_session("nonexistent", ForkPoint::Head)
        .expect_err("missing source must fail");
    assert!(matches!(err, SessionError::NotFound { id } if id == "nonexistent"));
}

#[test]
fn fork_session_at_user_turn_respects_turn_index_and_errors() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-2", "Turns", "model-a", "/work")
        .expect("create parent");
    store
        .append_message("parent-2", &Message::user("turn 0"))
        .expect("append turn 0");
    store
        .append_message("parent-2", &Message::assistant("reply 0"))
        .expect("append reply 0");
    store
        .append_message("parent-2", &Message::user("turn 1"))
        .expect("append turn 1");

    let forked_id = store
        .fork_session("parent-2", ForkPoint::UserTurn(0))
        .expect("fork at turn 0")
        .id;
    let meta = store
        .get_session(&forked_id)
        .expect("get fork")
        .expect("fork exists");
    assert_eq!(meta.parent_session_id.as_deref(), Some("parent-2"));
    assert_eq!(meta.forked_from_seq, Some(0));
    let msgs = store.load_messages(&forked_id).expect("load messages");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].message, Message::user("turn 0"));

    let missing = store
        .fork_session("missing", ForkPoint::UserTurn(0))
        .expect_err("missing session");
    assert!(matches!(missing, SessionError::NotFound { id } if id == "missing"));

    let oob = store
        .fork_session("parent-2", ForkPoint::UserTurn(5))
        .expect_err("out of bounds turn");
    assert!(matches!(
        oob,
        SessionError::InvalidRewindTarget {
            user_turn_index: 5,
            available_turns: 2,
            ..
        }
    ));
}

#[test]
fn fork_session_clamps_seq_and_survives_parent_deletion() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-del", "Parent", "model-a", "/work")
        .expect("create parent");
    store
        .append_message("parent-del", &Message::user("only turn"))
        .expect("append m0");

    let clamped_id = store
        .fork_session("parent-del", ForkPoint::Seq(99))
        .expect("fork with seq above max")
        .id;
    let clamped_meta = store
        .get_session(&clamped_id)
        .expect("get clamped fork")
        .expect("fork exists");
    assert_eq!(clamped_meta.forked_from_seq, Some(0));

    assert!(
        store
            .delete_session("parent-del")
            .expect("delete parent session")
    );
    let orphan = store
        .get_session(&clamped_id)
        .expect("get child after parent delete")
        .expect("child fork survives");
    assert_eq!(orphan.parent_session_id, None);
    assert_eq!(orphan.forked_from_seq, Some(0));
    assert_eq!(
        store.load_messages(&clamped_id).expect("load child").len(),
        1
    );
}

#[test]
fn fork_session_with_title_overrides_or_inherits_source_title() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-1", "Original Title", TEST_MODEL, "/work")
        .expect("create parent");
    store
        .append_message("parent-1", &Message::user("hello"))
        .expect("append message");

    let custom = store
        .fork_session_with_title("parent-1", ForkPoint::Head, Some("Custom Fork"))
        .expect("fork with custom title");
    assert_eq!(custom.title, "Custom Fork");
    assert_eq!(custom.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(custom.forked_from_seq, Some(0));

    let inherited = store
        .fork_session_with_title("parent-1", ForkPoint::Head, None)
        .expect("fork with inherited title");
    assert_eq!(inherited.title, "Original Title");
    assert_eq!(inherited.parent_session_id.as_deref(), Some("parent-1"));
}

#[test]
fn compaction_persistence_and_fork() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("sessions.db");

    let store = SessionStore::open(&db_path).expect("open session store");
    store
        .create_session("s1", "Compaction test", "mock-model", "/work")
        .expect("create session");
    store.append_message("s1", &Message::user("u0")).unwrap();
    store
        .append_message("s1", &Message::assistant("a0"))
        .unwrap();
    store.append_message("s1", &Message::user("u1")).unwrap();
    store
        .append_message("s1", &Message::assistant("a1"))
        .unwrap();
    store.append_message("s1", &Message::user("u2")).unwrap();

    let rec = store
        .record_compaction("s1", 1, "S1", "auto")
        .expect("record compaction");
    assert_eq!(rec.up_to_seq, 1);
    assert_eq!(store.latest_compaction("s1").unwrap(), Some(rec.clone()));

    // Active messages replace seq 0..=1 with the summary and keep seq 2, 3, 4.
    let active = store.load_active_messages("s1").expect("load active");
    assert_eq!(active.len(), 4);
    assert_eq!(active[0], rec.to_summary_message());
    assert_eq!(active[1], Message::user("u1"));
    assert_eq!(active[3], Message::user("u2"));
    // Full history remains non-destructively intact.
    assert_eq!(store.load_messages("s1").unwrap().len(), 5);

    // Fork at seq 2 copies the valid compaction (up_to_seq 1 <= 2).
    let fork_ok = store
        .fork_session("s1", ForkPoint::Seq(2))
        .expect("fork at seq 2")
        .id;
    assert_eq!(
        store
            .latest_compaction(&fork_ok)
            .unwrap()
            .map(|c| c.up_to_seq),
        Some(1)
    );
    // Fork at seq 0 excludes the compaction (up_to_seq 1 > 0).
    let fork_before = store
        .fork_session("s1", ForkPoint::Seq(0))
        .expect("fork at seq 0")
        .id;
    assert!(store.latest_compaction(&fork_before).unwrap().is_none());
}

#[test]
fn fork_before_compaction_excludes_boundary_compaction_and_preserves_earlier_epochs() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-multi", "Multi-epoch", TEST_MODEL, "/work")
        .expect("create session");
    for msg in [
        Message::user("e1 user"),
        Message::assistant("e1 assistant"),
        Message::user("e2 user"),
        Message::assistant("e2 assistant"),
        Message::user("cur user"),
        Message::assistant("cur assistant"),
    ] {
        store.append_message("s-multi", &msg).unwrap();
    }
    let epoch1_compaction = store
        .record_compaction("s-multi", 1, EPOCH_SUMMARY_ONE, "manual")
        .unwrap();
    store
        .record_compaction("s-multi", 3, EPOCH_SUMMARY_TWO, "auto")
        .unwrap();

    let epoch1_fork = store
        .fork_session_with_title(
            "s-multi",
            ForkPoint::BeforeCompaction(1),
            Some("Multi-epoch (epoch 1)"),
        )
        .expect("fork before epoch 1 compaction");
    assert_eq!(epoch1_fork.title, "Multi-epoch (epoch 1)");
    assert_eq!(epoch1_fork.parent_session_id.as_deref(), Some("s-multi"));
    assert_eq!(epoch1_fork.forked_from_seq, Some(1));
    assert!(store.latest_compaction(&epoch1_fork.id).unwrap().is_none());
    assert_eq!(
        store.load_active_messages(&epoch1_fork.id).unwrap(),
        vec![Message::user("e1 user"), Message::assistant("e1 assistant")]
    );

    let epoch2_fork = store
        .fork_session_with_title(
            "s-multi",
            ForkPoint::BeforeCompaction(3),
            Some("Multi-epoch (epoch 2)"),
        )
        .expect("fork before epoch 2 compaction");
    assert_eq!(epoch2_fork.title, "Multi-epoch (epoch 2)");
    assert_eq!(epoch2_fork.parent_session_id.as_deref(), Some("s-multi"));
    assert_eq!(epoch2_fork.forked_from_seq, Some(3));
    assert_eq!(
        store
            .latest_compaction(&epoch2_fork.id)
            .unwrap()
            .map(|c| c.up_to_seq),
        Some(1)
    );
    assert_eq!(
        store.load_active_messages(&epoch2_fork.id).unwrap(),
        vec![
            epoch1_compaction.to_summary_message(),
            Message::user("e2 user"),
            Message::assistant("e2 assistant"),
        ]
    );
}

#[test]
fn fork_session_rewrites_archived_transcript_session_pointer_to_fork_id() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-compact", "Parent", "model-a", "/work")
        .expect("create parent session");

    for msg in [
        Message::user("old turn"),
        Message::assistant("old reply"),
        Message::user("new turn"),
        Message::assistant("new reply"),
    ] {
        store.append_message("parent-compact", &msg).unwrap();
    }

    let subagent_outputs = vec![
        crate::compaction::CompactedSubagentOutput {
            profile: Some("reviewer".to_owned()),
            task: "Audit diff".to_owned(),
            output: "Looks clean.".to_owned(),
        },
        crate::compaction::CompactedSubagentOutput {
            profile: None,
            task: "Check docs".to_owned(),
            output: "Updated.".to_owned(),
        },
    ];
    let modified_files = vec!["crates/ox-core/src/session.rs".to_owned()];
    let read_files = vec!["Cargo.toml".to_owned()];
    let active_skills = vec!["rust".to_owned()];
    let active_skills_block = indoc! {r#"
        <active-skills>
        <skill name="rust">
        Use indoc.
        </skill>
        </active-skills>"#
    };

    let parent_recorded = store
        .record_compaction_structured(
            "parent-compact",
            1,
            &super::CompactionInsert {
                summary: "## Goal\nArchived parent transcript.",
                trigger: "manual",
                active_skills: &active_skills,
                active_skills_block: Some(active_skills_block),
                archived_seq_range: Some((0, 1)),
                subagent_outputs: &subagent_outputs,
                modified_files: &modified_files,
                read_files: &read_files,
            },
        )
        .expect("record parent compaction");

    let parent_loaded = store
        .latest_compaction("parent-compact")
        .expect("load parent compaction")
        .expect("parent compaction exists");
    assert_eq!(parent_loaded, parent_recorded);
    let parent_active = store
        .load_active_messages("parent-compact")
        .expect("load parent active messages");
    assert_eq!(parent_active[0], parent_recorded.to_summary_message());

    let forked = store
        .fork_session("parent-compact", ForkPoint::Head)
        .expect("fork compacted session");

    let forked_compaction = store
        .latest_compaction(&forked.id)
        .expect("load forked compaction")
        .expect("forked session should retain compaction record");
    assert_eq!(forked_compaction.archived_start_seq, Some(0));
    assert_eq!(forked_compaction.archived_end_seq, Some(1));
    assert_eq!(forked_compaction.active_skills, active_skills);
    assert_eq!(
        forked_compaction.active_skills_block.as_deref(),
        Some(active_skills_block)
    );
    assert_eq!(forked_compaction.subagent_outputs, subagent_outputs);
    assert_eq!(forked_compaction.modified_files, modified_files);
    assert_eq!(forked_compaction.read_files, read_files);
    assert_forked_summary_rendering(&store, &forked.id, &forked_compaction);

    // Parent compaction record remains untouched.
    let parent_compaction = store.latest_compaction("parent-compact").unwrap().unwrap();
    assert_eq!(
        parent_compaction.metadata().archived_session_id.as_deref(),
        Some("parent-compact")
    );
}

fn assert_forked_summary_rendering(
    store: &SessionStore,
    forked_id: &str,
    forked_compaction: &super::CompactionRecord,
) {
    assert_eq!(
        forked_compaction.metadata().archived_session_id.as_deref(),
        Some(forked_id)
    );
    assert_eq!(
        forked_compaction.metadata().archived_seq_range,
        Some((0, 1))
    );
    let summary_msg = forked_compaction.to_summary_message();
    assert_eq!(
        store.load_active_messages(forked_id).unwrap()[0],
        summary_msg
    );
    let [ContentBlock::Text { text: rendered }] = summary_msg.content.as_slice() else {
        panic!("expected single text block in rendered forked summary");
    };
    assert!(!rendered.contains("parent-compact"));
    assert!(rendered.contains(&format!("ox sessions show {forked_id} --full")));
    assert!(rendered.contains("<active-skills>"));
    assert!(rendered.contains("Looks clean."));
    assert!(rendered.contains("crates/ox-core/src/session.rs"));
    assert!(rendered.contains("Cargo.toml"));
}

#[test]
fn append_turn_messages_validates_structured_compaction_metadata_prefix() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-meta-match", "Match", TEST_MODEL, "/tmp")
        .expect("create session");
    store
        .append_message("s-meta-match", &Message::user("old 1"))
        .expect("append old 1");
    let record = store
        .record_compaction_structured(
            "s-meta-match",
            0,
            &super::CompactionInsert {
                summary: "Compacted summary",
                trigger: "manual",
                archived_seq_range: Some((0, 0)),
                modified_files: &["src/lib.rs".to_owned()],
                ..Default::default()
            },
        )
        .expect("record compaction");
    let summary_msg = record.to_summary_message();
    let [ContentBlock::Text { text: rendered }] = summary_msg.content.as_slice() else {
        panic!("expected text block");
    };

    // Matching text with `compaction: None` must be rejected as ConcurrentWrite.
    let err_missing_meta = store
        .append_turn_messages(
            "s-meta-match",
            &[Message::user(rendered), Message::user("next")],
            1,
            false,
        )
        .expect_err("missing compaction metadata must conflict");
    assert!(matches!(
        err_missing_meta,
        SessionError::ConcurrentWrite { .. }
    ));

    // Matching text with divergent `CompactionMetadata` must be rejected as ConcurrentWrite.
    let mut divergent_meta = record.metadata();
    divergent_meta.modified_files = vec!["src/other.rs".to_owned()];
    let err_divergent_meta = store
        .append_turn_messages(
            "s-meta-match",
            &[
                Message::user(rendered).with_compaction(divergent_meta),
                Message::user("next"),
            ],
            1,
            false,
        )
        .expect_err("divergent compaction metadata must conflict");
    assert!(matches!(
        err_divergent_meta,
        SessionError::ConcurrentWrite { .. }
    ));

    // Matching `CompactionMetadata` appends the new turn cleanly.
    store
        .append_turn_messages(
            "s-meta-match",
            &[summary_msg.clone(), Message::user("next")],
            1,
            false,
        )
        .expect("matching compaction metadata must succeed");
    assert_eq!(
        store
            .load_active_messages("s-meta-match")
            .expect("load active messages"),
        vec![summary_msg, Message::user("next")]
    );
}

const EPOCH_SUMMARY_ONE: &str = "Summary one";
const EPOCH_SUMMARY_TWO: &str = "Summary two";
const EPOCH_SUMMARY_TWO_REVISED: &str = "Summary two revised";

#[test]
fn list_session_epochs_tracks_initial_single_and_multiple_compactions() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-epochs", "Epochs", "model-a", "/work")
        .expect("create session");

    assert_eq!(store.list_session_epochs("s-epochs").unwrap(), Vec::new());

    store
        .append_message("s-epochs", &Message::user("first task"))
        .unwrap();
    store
        .append_message("s-epochs", &Message::assistant("first reply"))
        .unwrap();

    let initial = store.list_session_epochs("s-epochs").unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].epoch_index, 1);
    assert_eq!(initial[0].start_seq, 0);
    assert_eq!(initial[0].end_seq, 1);
    assert!(initial[0].is_current);
    assert_eq!(initial[0].message_count, 2);
    assert_eq!(initial[0].first_user_preview.as_deref(), Some("first task"));
    assert_eq!(initial[0].summary_preview, None);

    // Single compaction produces [Epoch 1, Current].
    store
        .append_message("s-epochs", &Message::user("second task"))
        .unwrap();
    store
        .append_message("s-epochs", &Message::assistant("second reply"))
        .unwrap();
    store
        .record_compaction("s-epochs", 1, EPOCH_SUMMARY_ONE, "manual")
        .unwrap();

    let single = store.list_session_epochs("s-epochs").unwrap();
    assert_eq!(single.len(), 2);
    assert_eq!(single[0].epoch_index, 1);
    assert_eq!((single[0].start_seq, single[0].end_seq), (0, 1));
    assert!(!single[0].is_current);
    assert_eq!(single[0].message_count, 2);
    assert_eq!(single[0].first_user_preview.as_deref(), Some("first task"));
    assert_eq!(single[0].summary_preview.as_deref(), Some("Summary one"));

    assert_eq!(single[1].epoch_index, 2);
    assert_eq!((single[1].start_seq, single[1].end_seq), (2, 3));
    assert!(single[1].is_current);
    assert_eq!(single[1].message_count, 2);
    assert_eq!(single[1].first_user_preview.as_deref(), Some("second task"));
    assert_eq!(single[1].summary_preview, None);

    // Multiple compactions produce [Epoch 1, Epoch 2, Current].
    store
        .append_message("s-epochs", &Message::user("third task"))
        .unwrap();
    store
        .record_compaction("s-epochs", 3, EPOCH_SUMMARY_TWO, "auto")
        .unwrap();

    let multi = store.list_session_epochs("s-epochs").unwrap();
    assert_eq!(multi.len(), 3);
    assert_eq!(
        (multi[0].epoch_index, multi[0].start_seq, multi[0].end_seq),
        (1, 0, 1)
    );
    assert!(!multi[0].is_current);
    assert_eq!(
        (multi[1].epoch_index, multi[1].start_seq, multi[1].end_seq),
        (2, 2, 3)
    );
    assert!(!multi[1].is_current);
    assert_eq!(multi[1].summary_preview.as_deref(), Some("Summary two"));
    assert_eq!(
        (multi[2].epoch_index, multi[2].start_seq, multi[2].end_seq),
        (3, 4, 4)
    );
    assert!(multi[2].is_current);
    assert_eq!(multi[2].first_user_preview.as_deref(), Some("third task"));

    store
        .record_compaction("s-epochs", 3, EPOCH_SUMMARY_TWO_REVISED, "manual")
        .unwrap();

    let deduped = store.list_session_epochs("s-epochs").unwrap();
    assert_eq!(deduped.len(), 3);
    assert_eq!(
        deduped[1].summary_preview.as_deref(),
        Some("Summary two revised")
    );
}

#[test]
fn load_epoch_messages_returns_inclusive_range_in_order() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-range", "Range", "model-a", "/work")
        .expect("create session");
    for idx in 0..4 {
        store
            .append_message("s-range", &Message::user(format!("msg {idx}")))
            .unwrap();
    }

    let slice = store.load_epoch_messages("s-range", 1, 2).unwrap();
    assert_eq!(slice, vec![Message::user("msg 1"), Message::user("msg 2")]);

    let empty = store.load_epoch_messages("s-range", 5, 6).unwrap();
    assert_eq!(empty, Vec::new());
}

#[test]
fn load_hydrated_active_messages_hydrates_blobs_and_errors_on_missing_blob() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s1", "Hydrate active", "model-a", "/work")
        .expect("create session");
    let attachment_msg = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("diagram.png".into()),
            source: AttachmentSource::Base64 {
                data: "iVBORw0KGgo=".into(),
            },
        }],
    );
    store
        .append_message("s1", &Message::user("before compaction"))
        .expect("append pre-compaction message");
    let compaction = store
        .record_compaction("s1", 0, "summary-0", "manual")
        .expect("record compaction");
    store
        .append_message("s1", &attachment_msg)
        .expect("append attachment message");

    let hydrated = store
        .load_hydrated_active_messages("s1")
        .expect("load hydrated active messages");
    assert_eq!(
        hydrated,
        vec![compaction.to_summary_message(), attachment_msg]
    );

    store
        .conn
        .execute("DELETE FROM blobs", [])
        .expect("delete stored blobs");
    let err = store
        .load_hydrated_active_messages("s1")
        .expect_err("missing blob should fail");
    assert!(matches!(err, SessionError::BlobNotFound { .. }));
}

#[test]
fn load_recent_messages_returns_tail_in_chronological_order_and_respects_compaction() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s1", "Recent", "model-a", "/work")
        .expect("create session");
    store.append_message("s1", &Message::user("m0")).unwrap();
    store
        .append_message("s1", &Message::assistant("m1"))
        .unwrap();
    store.append_message("s1", &Message::user("m2")).unwrap();
    store
        .append_message("s1", &Message::assistant("m3"))
        .unwrap();

    assert_eq!(
        store.load_recent_messages("s1", 0).unwrap(),
        (Vec::new(), false)
    );

    let last_two = (vec![Message::user("m2"), Message::assistant("m3")], false);
    assert_eq!(store.load_recent_messages("s1", 2).unwrap(), last_two);

    let compaction = store
        .record_compaction("s1", 1, "summary-0-1", "manual")
        .unwrap();
    assert_eq!(store.load_recent_messages("s1", 2).unwrap(), last_two);
    let (messages, has_summary) = store.load_recent_messages("s1", 5).unwrap();
    assert!(has_summary);
    assert_eq!(
        messages,
        vec![
            compaction.to_summary_message(),
            Message::user("m2"),
            Message::assistant("m3"),
        ]
    );
}

#[test]
fn create_child_session_links_parent_and_rejects_missing_parent() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-1", "Parent", TEST_MODEL, "/work")
        .expect("create parent");

    let child = store
        .create_child_session("child-1", "Child task", TEST_MODEL, "/work", "parent-1")
        .expect("create child session");
    assert_eq!(child.id, "child-1");
    assert_eq!(child.title, "Child task");
    assert_eq!(child.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(child.forked_from_seq, None);

    let fetched = store
        .get_session("child-1")
        .expect("get child")
        .expect("child exists");
    assert_eq!(fetched, child);

    let err = store
        .create_child_session("orphan-1", "Orphan", TEST_MODEL, "/work", "missing-parent")
        .expect_err("missing parent should fail");
    assert!(matches!(err, SessionError::NotFound { id } if id == "missing-parent"));
}

#[test]
fn list_child_sessions_returns_direct_children_in_order_with_counts() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("parent-1", "Parent", TEST_MODEL, "/work")
        .expect("create parent");
    store
        .create_session("other-root", "Other", TEST_MODEL, "/work")
        .expect("create other root");
    store
        .create_child_session("child-a", "First child", TEST_MODEL, "/work", "parent-1")
        .expect("create child-a");
    store
        .create_child_session("child-b", "Second child", TEST_MODEL, "/work", "parent-1")
        .expect("create child-b");
    store
        .create_child_session("grandchild", "Grandchild", TEST_MODEL, "/work", "child-a")
        .expect("create grandchild");

    store
        .append_message("child-b", &Message::user("hello"))
        .expect("append to child-b");
    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 100 WHERE id = 'child-a'",
            [],
        )
        .expect("set child-a updated_at");
    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 200 WHERE id = 'child-b'",
            [],
        )
        .expect("set child-b updated_at");

    let children = store
        .list_child_sessions("parent-1")
        .expect("list children");
    let ids: Vec<&str> = children.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["child-b", "child-a"]);
    assert_eq!(children[0].message_count, 1);
    assert_eq!(children[1].message_count, 0);
    assert_eq!(
        store
            .list_child_sessions("other-root")
            .expect("list empty children"),
        Vec::new()
    );
}

#[test]
fn session_list_cursor_roundtrips_and_rejects_malformed_tokens() {
    let cursor = SessionListCursor {
        updated_at: 1_700_000_000_123,
        id: "abc:def-001".to_owned(),
    };

    let encoded = cursor.encode();
    let decoded = SessionListCursor::decode(&encoded).expect("decode valid cursor");

    assert_eq!(decoded, cursor);
    for invalid in [
        "",
        "not-valid-base64!!!",
        &BASE64_URL_SAFE_NO_PAD.encode("no-colon"),
        &BASE64_URL_SAFE_NO_PAD.encode("not-an-int:session-1"),
        &BASE64_URL_SAFE_NO_PAD.encode("12345:"),
    ] {
        assert_eq!(
            SessionListCursor::decode(invalid),
            None,
            "expected malformed token `{invalid}` to be rejected"
        );
    }
}

#[test]
fn list_sessions_page_paginates_with_keyset_tie_breaking_and_cwd_filter() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    for (id, cwd, updated_at) in [
        ("s-1", "/work/a", 300),
        ("s-2", "/work/a", 200),
        ("s-3", "/work/a", 200),
        ("s-4", "/work/b", 200),
        ("s-5", "/work/a", 100),
    ] {
        store
            .create_session(id, id, TEST_MODEL, cwd)
            .expect("create session");
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![updated_at, id],
            )
            .expect("set updated_at");
    }

    let page1 = store
        .list_sessions_page(None, None, 2, SessionArchiveFilter::Active)
        .expect("page 1");
    let page1_ids: Vec<&str> = page1.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(page1_ids, vec!["s-1", "s-2"]);
    let cursor1 = page1.next_cursor.expect("cursor after page 1");
    assert_eq!(
        cursor1,
        SessionListCursor {
            updated_at: 200,
            id: "s-2".to_owned(),
        }
    );

    let page2 = store
        .list_sessions_page(None, Some(&cursor1), 2, SessionArchiveFilter::Active)
        .expect("page 2");
    let page2_ids: Vec<&str> = page2.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(page2_ids, vec!["s-3", "s-4"]);
    let cursor2 = page2.next_cursor.expect("cursor after page 2");

    let page3 = store
        .list_sessions_page(None, Some(&cursor2), 2, SessionArchiveFilter::Active)
        .expect("page 3");
    let page3_ids: Vec<&str> = page3.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(page3_ids, vec!["s-5"]);
    assert!(page3.next_cursor.is_none());

    let filtered_p1 = store
        .list_sessions_page(Some("/work/a"), None, 2, SessionArchiveFilter::Active)
        .expect("filtered page 1");
    let filtered_p1_ids: Vec<&str> = filtered_p1.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(filtered_p1_ids, vec!["s-1", "s-2"]);
    let filtered_cursor = filtered_p1.next_cursor.expect("filtered cursor");

    let filtered_p2 = store
        .list_sessions_page(
            Some("/work/a"),
            Some(&filtered_cursor),
            2,
            SessionArchiveFilter::Active,
        )
        .expect("filtered page 2");
    let filtered_p2_ids: Vec<&str> = filtered_p2.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(filtered_p2_ids, vec!["s-3", "s-5"]);
    assert!(filtered_p2.next_cursor.is_none());

    let empty = store
        .list_sessions_page(None, None, 0, SessionArchiveFilter::Active)
        .expect("limit 0 page");
    assert_eq!(empty.sessions, Vec::new());
    assert!(empty.next_cursor.is_none());
}

#[test]
fn update_working_dir_updates_directory_and_rejects_missing_session() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let created = store
        .create_session("session-1", "Title", TEST_MODEL, "/work/old")
        .expect("create session");

    store
        .update_working_dir("session-1", "/work/new")
        .expect("update working_dir");
    let updated = store
        .get_session("session-1")
        .expect("get session")
        .expect("session exists");
    assert_eq!(updated.working_dir, "/work/new");
    assert!(updated.updated_at >= created.updated_at);

    let err = store
        .update_working_dir("missing", "/work/new")
        .expect_err("missing session should fail");
    assert!(matches!(err, SessionError::NotFound { id } if id == "missing"));
}

#[test]
fn archive_and_unarchive_session_updates_timestamp_idempotently_and_rejects_missing() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let created = store
        .create_session("session-1", "Title", TEST_MODEL, "/work/repo")
        .expect("create session");
    assert_eq!(created.archived_at, None);

    store.archive_session("session-1").expect("archive session");
    let archived = store
        .get_session("session-1")
        .expect("get session")
        .expect("session exists");
    let first_archived_at = archived.archived_at.expect("archived_at set");
    assert_eq!(archived.updated_at, created.updated_at);

    store
        .conn
        .execute(
            "UPDATE sessions SET archived_at = ?1 WHERE id = 'session-1'",
            params![first_archived_at - 5_000],
        )
        .expect("backdate archived_at");
    store
        .archive_session("session-1")
        .expect("re-archive session");
    let still_archived = store
        .get_session("session-1")
        .expect("get session")
        .expect("session exists");
    assert_eq!(still_archived.archived_at, Some(first_archived_at - 5_000));

    store
        .unarchive_session("session-1")
        .expect("unarchive session");
    let restored = store
        .get_session("session-1")
        .expect("get session")
        .expect("session exists");
    assert_eq!(restored.archived_at, None);
    assert_eq!(restored.updated_at, created.updated_at);

    store
        .unarchive_session("session-1")
        .expect("unarchive active session");

    let archive_err = store
        .archive_session("missing")
        .expect_err("missing session should fail");
    assert!(matches!(archive_err, SessionError::NotFound { id } if id == "missing"));

    let unarchive_err = store
        .unarchive_session("missing")
        .expect_err("missing session should fail");
    assert!(matches!(unarchive_err, SessionError::NotFound { id } if id == "missing"));
}

#[test]
fn archive_filter_controls_session_listings_summaries_and_pages() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    for (id, updated_at) in [("s-active", 300), ("s-archived", 200), ("s-other", 100)] {
        store
            .create_session(id, id, TEST_MODEL, "/work/repo")
            .expect("create session");
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![updated_at, id],
            )
            .expect("set updated_at");
    }
    store
        .archive_session("s-archived")
        .expect("archive s-archived");

    let ids = |records: Vec<SessionRecord>| -> Vec<String> {
        records.into_iter().map(|r| r.id).collect()
    };
    let summary_ids = |summaries: Vec<SessionSummary>| -> Vec<String> {
        summaries.into_iter().map(|s| s.id).collect()
    };

    assert_eq!(
        ids(store
            .list_sessions(SessionArchiveFilter::Active)
            .expect("default list")),
        vec!["s-active", "s-other"]
    );
    assert_eq!(
        ids(store
            .list_sessions(SessionArchiveFilter::Archived)
            .expect("archived list")),
        vec!["s-archived"]
    );
    assert_eq!(
        ids(store
            .list_sessions(SessionArchiveFilter::All)
            .expect("all list")),
        vec!["s-active", "s-archived", "s-other"]
    );

    assert_eq!(
        summary_ids(
            store
                .list_session_summaries(SessionArchiveFilter::Active)
                .expect("default summaries")
        ),
        vec!["s-active", "s-other"]
    );
    assert_eq!(
        summary_ids(
            store
                .list_session_summaries(SessionArchiveFilter::Archived)
                .expect("archived summaries")
        ),
        vec!["s-archived"]
    );
    let all_summaries = store
        .list_session_summaries(SessionArchiveFilter::All)
        .expect("all summaries");
    assert_eq!(
        summary_ids(all_summaries.clone()),
        vec!["s-active", "s-archived", "s-other"]
    );
    assert!(all_summaries[0].archived_at.is_none());
    assert!(all_summaries[1].archived_at.is_some());

    let default_page = store
        .list_sessions_page(None, None, 10, SessionArchiveFilter::Active)
        .expect("page");
    assert_eq!(ids(default_page.sessions), vec!["s-active", "s-other"]);
    let archived_page = store
        .list_sessions_page(None, None, 10, SessionArchiveFilter::Archived)
        .expect("archived page");
    assert_eq!(ids(archived_page.sessions), vec!["s-archived"]);
}

#[test]
fn append_message_auto_unarchives_archived_session() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-archived", "Archived", TEST_MODEL, "/work")
        .expect("create session");
    store
        .archive_session("s-archived")
        .expect("archive session");
    assert!(
        store
            .get_session("s-archived")
            .expect("get archived")
            .expect("session exists")
            .archived_at
            .is_some()
    );

    store
        .append_message("s-archived", &Message::user("back to work"))
        .expect("append message");

    let restored = store
        .get_session("s-archived")
        .expect("get restored")
        .expect("session exists");
    assert!(restored.archived_at.is_none());
    let active_ids: Vec<String> = store
        .list_sessions(SessionArchiveFilter::Active)
        .expect("list active")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(active_ids, vec!["s-archived"]);
}

#[test]
fn prune_sessions_filters_by_age_keep_latest_archived_and_exclusions() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");

    let empty_err = store
        .prune_sessions_at(&PrunePolicy::default(), 10_000)
        .expect_err("empty prune policy must fail");
    assert!(matches!(empty_err, SessionError::EmptyPrunePolicy));

    for (id, updated_at) in [
        ("s4", 2_000),
        ("s1", 5_000),
        ("s2", 4_000),
        ("s3", 3_000),
        ("s5", 1_000),
    ] {
        if id == "s1" {
            store
                .create_child_session("s1", "Child of s4", TEST_MODEL, "/work", "s4")
                .expect("create child session");
        } else {
            store
                .create_session(id, id, TEST_MODEL, "/work")
                .expect("create session");
        }
        store
            .append_message(id, &Message::user(format!("msg for {id}")))
            .expect("append message");
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![updated_at, id],
            )
            .expect("set updated_at");
    }
    store.archive_session("s2").expect("archive s2");
    store.archive_session("s4").expect("archive s4");

    let archived_dry = store
        .prune_sessions_at(
            &PrunePolicy {
                older_than_ms: Some(2_500),
                archived_only: true,
                dry_run: true,
                ..PrunePolicy::default()
            },
            6_000,
        )
        .expect("dry-run archived older-than");
    assert!(archived_dry.dry_run);
    assert_eq!(
        archived_dry
            .pruned_sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["s4"]
    );
    assert_eq!(archived_dry.pruned_messages, 1);
    assert!(store.get_session("s4").expect("get s4").is_some());

    let mut excluded = std::collections::HashSet::new();
    excluded.insert("s3".to_owned());
    let policy = PrunePolicy {
        older_than_ms: Some(1_500),
        keep_latest: Some(2),
        archived_only: false,
        dry_run: true,
        exclude_session_ids: excluded.clone(),
    };
    let dry_report = store
        .prune_sessions_at(&policy, 6_000)
        .expect("dry-run combined");
    assert_eq!(
        dry_report
            .pruned_sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["s5", "s4"]
    );
    assert_eq!(dry_report.pruned_messages, 2);
    assert_eq!(dry_report.skipped_excluded, 1);

    let mut live_policy = policy;
    live_policy.dry_run = false;
    let report = store
        .prune_sessions_at(&live_policy, 6_000)
        .expect("execute prune");
    assert!(!report.dry_run);
    assert_eq!(report.pruned_sessions, dry_report.pruned_sessions);
    assert_eq!(report.pruned_messages, 2);
    assert_eq!(report.skipped_excluded, 1);

    let remaining: Vec<String> = store
        .list_sessions(SessionArchiveFilter::All)
        .expect("list remaining")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(remaining, vec!["s1", "s2", "s3"]);
    let s1 = store.get_session("s1").expect("get s1").expect("s1 exists");
    assert_eq!(s1.parent_session_id, None);
}

#[test]
fn prune_and_gc_reclaim_orphan_blobs_while_preserving_shared_blobs() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-old", "Old", TEST_MODEL, "/work")
        .expect("create s-old");
    store
        .create_session("s-keep", "Keep", TEST_MODEL, "/work")
        .expect("create s-keep");

    let shared_bytes = b"shared attachment payload";
    let unique_bytes = b"unique old attachment payload that should be reclaimed";
    let shared_sha = sha256_hex(shared_bytes);
    let unique_sha = sha256_hex(unique_bytes);

    let shared_block = ContentBlock::Attachment {
        media_type: "image/png".to_owned(),
        filename: Some("shared.png".to_owned()),
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(shared_bytes),
        },
    };
    let unique_block = ContentBlock::Attachment {
        media_type: "image/png".to_owned(),
        filename: Some("unique.png".to_owned()),
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(unique_bytes),
        },
    };

    store
        .append_message(
            "s-old",
            &Message::new(Role::User, vec![shared_block.clone(), unique_block]),
        )
        .expect("append to s-old");
    store
        .append_message("s-keep", &Message::new(Role::User, vec![shared_block]))
        .expect("append to s-keep");

    store.archive_session("s-old").expect("archive s-old");

    let dry = store
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            dry_run: true,
            ..PrunePolicy::default()
        })
        .expect("dry-run prune");
    assert_eq!(dry.pruned_sessions.len(), 1);
    assert_eq!(dry.pruned_blobs, 1);
    assert_eq!(dry.reclaimed_blob_bytes, unique_bytes.len() as u64);
    assert!(store.get_blob(&unique_sha).expect("get unique").is_some());

    let report = store
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            ..PrunePolicy::default()
        })
        .expect("prune s-old");
    assert_eq!(report.pruned_sessions.len(), 1);
    assert_eq!(report.pruned_blobs, 1);
    assert_eq!(report.reclaimed_blob_bytes, unique_bytes.len() as u64);
    assert!(store.get_blob(&unique_sha).expect("get unique").is_none());
    assert_eq!(
        store.get_blob(&shared_sha).expect("get shared"),
        Some(shared_bytes.to_vec())
    );

    assert!(store.delete_session("s-keep").expect("delete s-keep"));
    assert!(
        store
            .get_blob(&shared_sha)
            .expect("still present")
            .is_some()
    );
    let gc = store.gc_orphan_blobs().expect("gc orphan blobs");
    assert_eq!(gc.pruned_blobs, 1);
    assert_eq!(gc.reclaimed_bytes, shared_bytes.len() as u64);
    assert!(store.get_blob(&shared_sha).expect("gc removed").is_none());
}

#[test]
fn vacuum_compacts_file_store_and_truncates_wal() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = SessionStore::open(&db_path).expect("open file store");

    store
        .create_session("s-keep", "Keep", TEST_MODEL, "/work")
        .expect("create keep");
    store
        .append_message("s-keep", &Message::user("keep me"))
        .expect("append keep");

    store
        .create_session("s-big", "Big", TEST_MODEL, "/work")
        .expect("create big");
    let big_payload = vec![b'x'; 256 * 1024];
    store
        .append_message(
            "s-big",
            &Message::new(
                Role::User,
                vec![ContentBlock::Attachment {
                    media_type: "application/octet-stream".to_owned(),
                    filename: Some("big.bin".to_owned()),
                    source: AttachmentSource::Base64 {
                        data: BASE64_STANDARD.encode(&big_payload),
                    },
                }],
            ),
        )
        .expect("append big blob");
    store.archive_session("s-big").expect("archive big");

    let prune = store
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            ..PrunePolicy::default()
        })
        .expect("prune big");
    assert_eq!(prune.pruned_sessions.len(), 1);
    assert_eq!(prune.pruned_blobs, 1);

    let vacuum = store.vacuum().expect("vacuum store");
    assert!(vacuum.before_total_bytes() > vacuum.after_total_bytes());
    assert!(vacuum.reclaimed_bytes() > 0);
    assert_eq!(vacuum.after_wal_bytes, 0);

    // Surviving session remains intact after compaction.
    let kept = store
        .get_session("s-keep")
        .expect("get keep")
        .expect("keep exists");
    assert_eq!(kept.title, "Keep");
}

#[test]
fn append_turn_messages_allows_hydrated_attachment_prefix_and_mid_run_steering() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-attach", "Attachments", TEST_MODEL, "/work")
        .expect("create session");

    let payload = b"hello image bytes";
    let user_with_img = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: Some("shot.png".to_owned()),
            source: AttachmentSource::Base64 {
                data: BASE64_STANDARD.encode(payload),
            },
        }],
    );
    store
        .append_message("s-attach", &user_with_img)
        .expect("persist attachment message");

    let hydrated = store
        .load_hydrated_active_messages("s-attach")
        .expect("load hydrated");
    assert_eq!(hydrated.len(), 1);

    let steering = Message::user("steer mid-run");
    store
        .append_message("s-attach", &steering)
        .expect("flush steering");

    let mut final_messages = hydrated;
    final_messages.push(steering);
    final_messages.push(Message::assistant("done after steering"));

    store
        .append_turn_messages("s-attach", &final_messages, 1, false)
        .expect("matching hydrated prefix and mid-run steering should succeed");

    let reloaded = store
        .load_hydrated_active_messages("s-attach")
        .expect("reload hydrated");
    assert_eq!(reloaded, final_messages);
}

#[test]
fn append_turn_messages_rejects_concurrent_writer_prefix_conflict() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");

    let writer_a = SessionStore::open(&db_path).expect("open writer a");
    let writer_b = SessionStore::open(&db_path).expect("open writer b");

    writer_a
        .create_session("s-race", "Shared", TEST_MODEL, "/work")
        .expect("create session");
    writer_a
        .append_message("s-race", &Message::user("initial prompt"))
        .expect("append initial user");
    writer_a
        .append_message("s-race", &Message::assistant("initial reply"))
        .expect("append initial assistant");

    let prefix_a = writer_a
        .load_active_messages("s-race")
        .expect("writer a loads prefix");
    let prefix_b = writer_b
        .load_active_messages("s-race")
        .expect("writer b loads prefix");
    assert_eq!(prefix_a.len(), 2);
    assert_eq!(prefix_b.len(), 2);

    let mut turn_a = prefix_a.clone();
    turn_a.push(Message::user("writer a follow-up"));
    turn_a.push(Message::assistant("writer a answer"));

    let mut turn_b = prefix_b.clone();
    turn_b.push(Message::user("writer b follow-up"));
    turn_b.push(Message::assistant("writer b answer"));

    writer_a
        .append_turn_messages("s-race", &turn_a, prefix_a.len(), false)
        .expect("first writer appends cleanly");

    let err = writer_b
        .append_turn_messages("s-race", &turn_b, prefix_b.len(), false)
        .expect_err("second concurrent writer must fail with conflict");
    assert!(matches!(
        err,
        SessionError::ConcurrentWrite {
            ref session_id,
            expected_prefix_len: 2,
            actual_len: 4,
        } if session_id == "s-race"
    ));

    let persisted = writer_a
        .load_active_messages("s-race")
        .expect("reload after conflict");
    assert_eq!(persisted, turn_a);

    let equal_len_conflict = SessionError::ConcurrentWrite {
        session_id: "s-race".to_owned(),
        expected_prefix_len: 2,
        actual_len: 2,
    };
    assert!(
        equal_len_conflict.to_string().contains("diverged"),
        "equal-length conflict should report divergence: {equal_len_conflict}"
    );
}

#[test]
fn append_turn_messages_rejects_concurrent_rewind_to_zero() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");

    let writer_a = SessionStore::open(&db_path).expect("open writer a");
    let writer_b = SessionStore::open(&db_path).expect("open writer b");

    writer_a
        .create_session("s-rewind", "Rewind race", TEST_MODEL, "/work")
        .expect("create session");
    writer_a
        .append_message("s-rewind", &Message::user("turn 0"))
        .expect("append user");
    writer_a
        .append_message("s-rewind", &Message::assistant("reply 0"))
        .expect("append assistant");

    let prefix_b = writer_b
        .load_active_messages("s-rewind")
        .expect("writer b loads prefix");
    assert_eq!(prefix_b.len(), 2);

    writer_a
        .rewind("s-rewind", RewindTarget::BeforeUserTurn(0))
        .expect("writer a rewinds to zero");
    assert_eq!(
        writer_a
            .load_active_messages("s-rewind")
            .expect("load after rewind"),
        Vec::new()
    );

    let mut turn_b = prefix_b.clone();
    turn_b.push(Message::user("stale turn"));
    let err = writer_b
        .append_turn_messages("s-rewind", &turn_b, prefix_b.len(), false)
        .expect_err("stale writer must fail after concurrent rewind to zero");
    assert!(matches!(
        err,
        SessionError::ConcurrentWrite {
            ref session_id,
            expected_prefix_len: 2,
            actual_len: 0,
        } if session_id == "s-rewind"
    ));
    assert_eq!(
        writer_a
            .load_active_messages("s-rewind")
            .expect("session stays empty"),
        Vec::new()
    );
}

#[test]
fn append_turn_messages_rolls_back_atomically_on_invalid_attachment() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-rollback", "Atomic", TEST_MODEL, "/work")
        .expect("create session");
    store
        .set_updated_at("s-rollback", 1_000)
        .expect("pin updated_at");

    let valid_bytes = b"should roll back";
    let valid_sha = sha256_hex(valid_bytes);
    let messages = vec![
        Message::new(
            Role::User,
            vec![ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: Some("ok.png".to_owned()),
                source: AttachmentSource::Base64 {
                    data: BASE64_STANDARD.encode(valid_bytes),
                },
            }],
        ),
        Message::new(
            Role::User,
            vec![ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: Some("bad.png".to_owned()),
                source: AttachmentSource::Base64 {
                    data: "%%%not-valid-base64%%%".to_owned(),
                },
            }],
        ),
    ];

    let err = store
        .append_turn_messages("s-rollback", &messages, 0, false)
        .expect_err("invalid base64 must fail transaction");
    assert!(matches!(err, SessionError::InvalidBase64(_)));
    assert_eq!(
        store.load_messages("s-rollback").expect("load messages"),
        Vec::new()
    );
    assert!(
        store
            .get_blob(&valid_sha)
            .expect("check rolled-back blob")
            .is_none()
    );
    assert_eq!(
        store
            .get_session("s-rollback")
            .expect("get session")
            .expect("session exists")
            .updated_at,
        1_000
    );
}

#[test]
fn open_readonly_reads_existing_db_and_does_not_create_missing_db() {
    let dir = tempdir().expect("tempdir");
    let existing_db = dir.path().join("existing.db");
    let store = SessionStore::open(&existing_db).expect("create db");
    store
        .create_session("s-old", "Old", TEST_MODEL, "/work")
        .expect("create session");
    store.archive_session("s-old").expect("archive session");
    drop(store);

    let readonly = SessionStore::open_readonly(&existing_db).expect("open existing read-only");
    let report = readonly
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            dry_run: true,
            ..PrunePolicy::default()
        })
        .expect("dry-run prune on read-only store");
    assert_eq!(report.pruned_sessions.len(), 1);
    assert_eq!(report.pruned_sessions[0].id, "s-old");

    let missing_db = dir.path().join("missing.db");
    assert!(
        SessionStore::open_readonly(&missing_db).is_err(),
        "opening missing db read-only must fail"
    );
    assert!(
        !missing_db.exists(),
        "open_readonly must not create missing database file"
    );
}

#[test]
fn normalize_working_dir_canonicalizes_symlinks_and_trims_trailing_slashes() {
    let dir = tempdir().expect("tempdir");
    let real_dir = dir.path().join("real-proj");
    let link_dir = dir.path().join("link-proj");
    std::fs::create_dir(&real_dir).expect("create real dir");
    std::os::unix::fs::symlink(&real_dir, &link_dir).expect("create symlink");

    let expected = std::fs::canonicalize(&real_dir)
        .expect("canonicalize real dir")
        .display()
        .to_string();
    let link_with_slash = format!("{}/", link_dir.display());
    let real_with_slashes = format!("{}///", real_dir.display());

    assert_eq!(
        SessionStore::normalize_working_dir(&link_with_slash),
        expected
    );
    assert_eq!(
        SessionStore::normalize_working_dir(&real_with_slashes),
        expected
    );
    assert_eq!(
        SessionStore::normalize_working_dir("/nonexistent/dir/"),
        "/nonexistent/dir"
    );
    assert_eq!(SessionStore::normalize_working_dir("/"), "/");

    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let created = store
        .create_session("s-norm", "Normalized", TEST_MODEL, &link_with_slash)
        .expect("create session");
    assert_eq!(created.working_dir, expected);

    let child = store
        .create_child_session("s-child", "Child", TEST_MODEL, &real_with_slashes, "s-norm")
        .expect("create child session");
    assert_eq!(child.working_dir, expected);

    let page = store
        .list_sessions_page(
            Some(&link_with_slash),
            None,
            10,
            SessionArchiveFilter::Active,
        )
        .expect("list sessions by symlinked cwd");
    assert_eq!(page.sessions.len(), 2);

    store
        .update_working_dir("s-norm", &link_with_slash)
        .expect("update working dir");
    let updated = store
        .get_session("s-norm")
        .expect("get session")
        .expect("session exists");
    assert_eq!(updated.working_dir, expected);
}

#[test]
fn is_placeholder_session_title_matches_blank_and_defaults_only() {
    for placeholder in [
        "",
        "   \n\t ",
        DEFAULT_SESSION_TITLE,
        "  Untitled  ",
        INTERACTIVE_PLACEHOLDER_TITLE,
        "  Interactive session  ",
    ] {
        assert!(
            is_placeholder_session_title(placeholder),
            "expected placeholder: {placeholder:?}"
        );
    }

    for custom in [
        "My custom title",
        "untitled",
        "interactive session",
        "Untitled draft",
        "Interactive session notes",
    ] {
        assert!(
            !is_placeholder_session_title(custom),
            "expected non-placeholder: {custom:?}"
        );
    }
}

#[test]
fn derive_session_title_normalizes_and_truncates() {
    let long_prompt = "a".repeat(80);
    let expected_long = format!("{}...", "a".repeat(60));
    let cases = [
        ("whitespace only", "   \n\t  ", "Untitled"),
        (
            "collapses whitespace",
            "  fix   failing\n tests ",
            "fix failing tests",
        ),
        (
            "truncates past 60 chars",
            long_prompt.as_str(),
            expected_long.as_str(),
        ),
    ];

    for (label, prompt, expected) in cases {
        assert_eq!(derive_session_title(prompt), expected, "case: {label}");
    }
}

#[test]
fn derive_session_title_from_message_extracts_and_truncates_text_blocks() {
    let attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };
    let emoji_prompt = "🦀".repeat(65);
    let expected_emoji = format!("{}...", "🦀".repeat(60));

    assert_eq!(
        derive_session_title_from_message(&Message::user("  fix   failing\n tests ")),
        Some("fix failing tests".to_owned())
    );
    assert_eq!(
        derive_session_title_from_message(&Message::new(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "first part".into(),
                },
                ContentBlock::Text {
                    text: "second   part".into(),
                },
            ],
        )),
        Some("first part second part".to_owned())
    );
    assert_eq!(
        derive_session_title_from_message(&Message::user("   \n\t  ")),
        None
    );
    assert_eq!(
        derive_session_title_from_message(&Message::new(Role::User, vec![attachment.clone()])),
        None
    );
    assert_eq!(
        derive_session_title_from_message(&Message::new(
            Role::User,
            vec![
                attachment,
                ContentBlock::Text {
                    text: "Explain this screenshot".into(),
                },
            ],
        )),
        Some("Explain this screenshot".to_owned())
    );
    assert_eq!(
        derive_session_title_from_message(&Message::user(emoji_prompt)),
        Some(expected_emoji)
    );
}

#[test]
fn loaded_skills_and_compaction_active_skills_round_trip_across_resume_fork_and_rewind() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-skills", "Skills", TEST_MODEL, "/tmp")
        .expect("create session");

    let msg0 = Message::user("first").with_loaded_skills(vec!["rust".into()]);
    let stored0 = store
        .append_message("s-skills", &msg0)
        .expect("append msg0");
    assert_eq!(stored0.message.loaded_skills, vec!["rust"]);

    let msg1 = Message::assistant("reply");
    let msg2 = Message::user("second").with_loaded_skills(vec!["sql".into()]);
    store
        .append_turn_messages(
            "s-skills",
            &[msg0.clone(), msg1.clone(), msg2.clone()],
            1,
            false,
        )
        .expect("append turn messages");

    // Divergent loaded_skills on an already-persisted prefix must be rejected as ConcurrentWrite.
    let err = store
        .append_turn_messages(
            "s-skills",
            &[
                Message::user("first").with_loaded_skills(vec!["different".into()]),
                msg1.clone(),
                msg2.clone(),
                Message::assistant("reply 2"),
            ],
            3,
            false,
        )
        .expect_err("mismatched loaded_skills must conflict");
    assert!(matches!(err, SessionError::ConcurrentWrite { .. }));

    let loaded = store.load_messages("s-skills").expect("load messages");
    assert_eq!(loaded[0].message.loaded_skills, vec!["rust"]);
    assert_eq!(loaded[1].message.loaded_skills, Vec::<String>::new());
    assert_eq!(loaded[2].message.loaded_skills, vec!["sql"]);
    assert_eq!(
        store
            .hydrate_message(&loaded[0].message)
            .expect("hydrate")
            .loaded_skills,
        vec!["rust"]
    );

    let rust_skill = vec!["rust".to_owned()];
    let insert = super::CompactionInsert {
        summary: "Compacted",
        trigger: "manual",
        active_skills: &rust_skill,
        ..Default::default()
    };
    let record = store
        .record_compaction_structured("s-skills", 1, &insert)
        .expect("record compaction with skills");
    assert_eq!(record.active_skills, rust_skill);
    assert_eq!(
        record.to_summary_message(),
        Message::user("<compaction-summary>\nCompacted\n</compaction-summary>")
            .with_loaded_skills(rust_skill.clone())
            .with_compaction(record.metadata())
    );

    assert_compacted_skill_queries(&store, "s-skills", &rust_skill);

    let forked = store.fork_session("s-skills", ForkPoint::Head).unwrap();
    let forked_active = store.load_active_messages(&forked.id).unwrap();
    assert_eq!(forked_active.len(), 2);
    assert_eq!(forked_active[0].loaded_skills, vec!["rust"]);
    assert_eq!(forked_active[1].loaded_skills, vec!["sql"]);
    let forked_compaction = store.latest_compaction(&forked.id).unwrap().unwrap();
    assert_eq!(forked_compaction.active_skills, vec!["rust"]);

    store
        .rewind("s-skills", RewindTarget::AfterUserTurn(0))
        .unwrap();
    assert!(store.latest_compaction("s-skills").unwrap().is_none());
    let rewound = store.load_active_messages("s-skills").unwrap();
    assert_eq!(rewound.len(), 1);
    assert_eq!(rewound[0].loaded_skills, vec!["rust"]);
}

fn assert_compacted_skill_queries(store: &SessionStore, session_id: &str, rust_skill: &[String]) {
    let sql_skill = vec!["sql".to_owned()];
    let active = store.load_active_messages(session_id).unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].loaded_skills, rust_skill);
    assert_eq!(active[1].loaded_skills, sql_skill);
    let (recent, has_summary) = store.load_recent_messages(session_id, 5).unwrap();
    assert!(has_summary);
    assert_eq!(recent[0].loaded_skills, rust_skill);
    assert_eq!(recent[1].loaded_skills, sql_skill);
    let epoch_msgs = store.load_epoch_messages(session_id, 0, 2).unwrap();
    assert_eq!(epoch_msgs[0].loaded_skills, rust_skill);
    assert_eq!(epoch_msgs[2].loaded_skills, sql_skill);
}

#[test]
fn message_display_persists_deduplicates_blobs_hydrates_forks_and_titles() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-disp", "Untitled", TEST_MODEL, "/work")
        .expect("create session");

    let attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(b"png-bytes"),
        },
    };
    let raw_blocks = vec![
        ContentBlock::Text {
            text: "please $review ".into(),
        },
        attachment.clone(),
    ];
    let expanded_blocks = vec![
        ContentBlock::Text {
            text: "<skill name=\"review\">\nCheck bugs.\n</skill>\n\nplease $review ".into(),
        },
        attachment,
    ];
    let msg = Message::user_blocks(expanded_blocks)
        .with_loaded_skills(vec!["review".into()])
        .with_display(crate::message::MessageDisplay::UserPrompt {
            content: raw_blocks.clone(),
        });

    assert_eq!(
        derive_session_title_from_message(&msg).as_deref(),
        Some("please $review")
    );

    let stored = store.append_message("s-disp", &msg).expect("append");
    let blob_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .expect("count blobs");
    assert_eq!(blob_count, 1, "display attachment must share blob row");
    assert!(matches!(
        stored.message.display_content(),
        [
            ContentBlock::Text { text },
            ContentBlock::Attachment {
                source: AttachmentSource::BlobRef { .. },
                ..
            }
        ] if text == "please $review "
    ));

    // Epoch first_user_turn_preview uses display_content().
    let epochs = store.list_session_epochs("s-disp").expect("list epochs");
    assert_eq!(epochs.len(), 1);
    assert_eq!(
        epochs[0].first_user_preview.as_deref(),
        Some("please $review")
    );

    let hydrated = store
        .load_hydrated_active_messages("s-disp")
        .expect("load hydrated");
    assert_eq!(hydrated.len(), 1);
    assert_eq!(hydrated[0].display_content(), raw_blocks.as_slice());

    let (recent, _) = store
        .load_recent_messages("s-disp", 10)
        .expect("load recent");
    assert_eq!(
        recent[0].display_metadata(),
        stored.message.display_metadata()
    );

    let forked = store
        .fork_session("s-disp", ForkPoint::Head)
        .expect("fork session");
    let forked_hydrated = store
        .load_hydrated_active_messages(&forked.id)
        .expect("load forked hydrated");
    assert_eq!(forked_hydrated[0].display_content(), raw_blocks.as_slice());
}

#[test]
fn append_turn_messages_persists_display_and_detects_display_mismatch() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-turn", "Turn display", TEST_MODEL, "/work")
        .expect("create session");

    let first_raw = vec![ContentBlock::Text {
        text: "first $review".into(),
    }];
    let first = Message::user("<skill name=\"review\">Body</skill>\n\nfirst $review")
        .with_loaded_skills(vec!["review".into()])
        .with_display(crate::message::MessageDisplay::UserPrompt { content: first_raw });
    store.append_message("s-turn", &first).expect("append");

    let reply = Message::assistant("Done.");
    let follow_attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("second.png".into()),
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(b"second-png-bytes"),
        },
    };
    let follow_raw = vec![
        ContentBlock::Text {
            text: "next $review ".into(),
        },
        follow_attachment.clone(),
    ];
    let follow = Message::user_blocks(vec![
        ContentBlock::Text {
            text: "<skill name=\"review\">Body</skill>\n\nnext $review ".into(),
        },
        follow_attachment,
    ])
    .with_loaded_skills(vec!["review".into()])
    .with_display(crate::message::MessageDisplay::UserPrompt {
        content: follow_raw.clone(),
    });
    store
        .append_turn_messages(
            "s-turn",
            &[first.clone(), reply.clone(), follow.clone()],
            1,
            false,
        )
        .expect("append turn messages");

    let hydrated = store
        .load_hydrated_active_messages("s-turn")
        .expect("load hydrated");
    assert_eq!(hydrated.len(), 3);
    assert_eq!(hydrated[2].display_content(), follow_raw.as_slice());

    let mismatched = Message::user_blocks(first.content)
        .with_loaded_skills(first.loaded_skills)
        .with_display(crate::message::MessageDisplay::UserPrompt {
            content: vec![ContentBlock::Text {
                text: "different raw".into(),
            }],
        });
    assert!(matches!(
        store.append_turn_messages("s-turn", &[mismatched, reply, follow], 1, false),
        Err(SessionError::ConcurrentWrite { .. })
    ));
}

#[test]
fn gc_orphan_blobs_preserves_blobs_referenced_only_from_message_display() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-blob", "Display blob", TEST_MODEL, "/work")
        .expect("create session");

    let display_only_attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("raw-only.png".into()),
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(b"display-only-bytes"),
        },
    };
    let msg = Message::user("expanded text without attachment").with_display(
        crate::message::MessageDisplay::UserPrompt {
            content: vec![display_only_attachment],
        },
    );
    store.append_message("s-blob", &msg).expect("append");

    let gc = store.gc_orphan_blobs().expect("gc orphan blobs");
    assert_eq!(gc.pruned_blobs, 0);

    let hydrated = store
        .load_hydrated_active_messages("s-blob")
        .expect("hydrate after gc");
    assert!(matches!(
        hydrated[0].display_content(),
        [ContentBlock::Attachment {
            source: AttachmentSource::Base64 { .. },
            ..
        }]
    ));
}

#[test]
fn open_readonly_reads_legacy_v2_database_without_display_column() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("legacy-v2.sqlite");
    seed_legacy_v2_db_without_display(&db_path);

    let ro = SessionStore::open_readonly(&db_path).expect("open readonly");
    let session = ro
        .get_session("s1")
        .expect("get_session")
        .expect("legacy session exists");
    assert_eq!(session.cost_micros, None);
    let listed = ro
        .list_sessions(SessionArchiveFilter::All)
        .expect("list_sessions");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].cost_micros, None);
    let page = ro
        .list_sessions_page(None, None, 10, SessionArchiveFilter::All)
        .expect("list_sessions_page");
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].cost_micros, None);
    let loaded = ro.load_messages("s1").expect("load_messages");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].message.display, None);
    assert_eq!(
        ro.load_active_messages("s1")
            .expect("load_active_messages")
            .len(),
        1
    );
    assert_eq!(
        ro.load_recent_messages("s1", 5)
            .expect("load_recent_messages")
            .0
            .len(),
        1
    );
    assert_eq!(
        ro.load_epoch_messages("s1", 0, 0)
            .expect("load_epoch_messages")
            .len(),
        1
    );
    assert_eq!(
        ro.prune_sessions(&PrunePolicy {
            keep_latest: Some(0),
            dry_run: true,
            ..Default::default()
        })
        .expect("dry-run prune on legacy v2 db")
        .pruned_blobs,
        1
    );
}

fn seed_legacy_v2_db_without_display(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path).expect("create db");
    conn.execute_batch(&formatdoc! {r#"
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            model TEXT NOT NULL,
            working_dir TEXT NOT NULL,
            parent_session_id TEXT,
            forked_from_seq INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            archived_at INTEGER
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            loaded_skills TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL,
            UNIQUE (session_id, seq)
        );
        CREATE TABLE compactions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            up_to_seq INTEGER NOT NULL,
            summary TEXT NOT NULL,
            trigger TEXT NOT NULL,
            active_skills TEXT NOT NULL DEFAULT '[]',
            archived_start_seq INTEGER,
            archived_end_seq INTEGER,
            active_skills_block TEXT,
            subagent_outputs TEXT NOT NULL DEFAULT '[]',
            modified_files TEXT NOT NULL DEFAULT '[]',
            read_files TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL
        );
        CREATE TABLE blobs (
            sha256 TEXT PRIMARY KEY,
            media_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            data BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE file_snapshots (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            turn_seq INTEGER,
            tool_call_id TEXT NOT NULL,
            path TEXT NOT NULL,
            existed INTEGER NOT NULL,
            pre_blob_sha256 TEXT,
            pre_size_bytes INTEGER,
            pre_mode INTEGER,
            oversized INTEGER NOT NULL DEFAULT 0,
            post_sha256 TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        INSERT INTO blobs (sha256, media_type, size_bytes, data, created_at)
        VALUES ('deadbeef', 'image/png', 4, X'01020304', 1);
        INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
        VALUES ('s1', 'Legacy', '{TEST_MODEL}', '/work', 1, 1);
        INSERT INTO messages (session_id, seq, role, content, loaded_skills, created_at)
        VALUES ('s1', 0, 'user', '[{{"type":"text","text":"hello"}}]', '[]', 1);
        PRAGMA user_version = 2;
    "#})
        .expect("seed legacy v2 db");
}

#[test]
fn background_notifications_display_roundtrips_through_sqlite() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s-bg", "Background session", TEST_MODEL, "/work")
        .expect("create session");

    let display = crate::message::MessageDisplay::BackgroundNotifications {
        notifications: vec![
            crate::message::BackgroundNotification::Subagent(
                crate::message::SubagentNotification {
                    agent_name: "worker-1".into(),
                    description: "Check build".into(),
                    status: crate::message::SubagentNotificationStatus::Completed,
                    summary: "Build green".into(),
                    detail: "All checks passed.".into(),
                },
            ),
            crate::message::BackgroundNotification::Task(
                crate::message::BackgroundTaskNotification {
                    task_id: "bg-1".into(),
                    kind: "bash".into(),
                    label: "cargo test".into(),
                    status: crate::plugin::TaskFinalState::Failed,
                    exit_code: Some(101),
                    duration_ms: Some(4_200),
                    detail: "2 tests failed\nsee log".into(),
                    output_path: Some("/tmp/bg-1.log".into()),
                },
            ),
        ],
    };
    let msg = Message::user("Background notifications").with_display(display.clone());
    let reply = Message::assistant("Investigating.");

    store
        .append_turn_messages("s-bg", &[msg, reply], 0, false)
        .expect("append turn");

    let loaded = store
        .load_hydrated_active_messages("s-bg")
        .expect("load active");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].display_metadata(), Some(&display));
}

#[test]
fn legacy_subagent_notifications_and_unknown_display_degrade_safely_for_load_and_gc() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let orphan_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let protected_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    seed_legacy_and_unknown_display_fixture(&store, orphan_sha, protected_sha);

    let loaded_raw = store.load_messages("s-keep").expect("load raw messages");
    let loaded_active = store
        .load_hydrated_active_messages("s-keep")
        .expect("load active messages");

    let expected_legacy = crate::message::MessageDisplay::BackgroundNotifications {
        notifications: vec![crate::message::BackgroundNotification::Subagent(
            crate::message::SubagentNotification {
                agent_name: "worker-1".into(),
                description: "Audit attachments".into(),
                status: crate::message::SubagentNotificationStatus::Completed,
                summary: r#"Checked "blob_ref" handling"#.into(),
                detail: r#"Mentioned "blob_ref" in output."#.into(),
            },
        )],
    };
    assert_eq!(loaded_raw.len(), 2);
    assert_eq!(
        loaded_raw[0].message.display_metadata(),
        Some(&expected_legacy)
    );
    assert_eq!(loaded_raw[1].message.display_metadata(), None);
    assert_eq!(loaded_active.len(), 2);
    assert_eq!(loaded_active[0].display_metadata(), Some(&expected_legacy));
    assert_eq!(loaded_active[1].display_metadata(), None);

    let gc_report = store
        .gc_orphan_blobs()
        .expect("gc_orphan_blobs should tolerate legacy and unknown display JSON");
    assert_eq!(gc_report.pruned_blobs, 1);
    assert_eq!(gc_report.reclaimed_bytes, 2);
    let protected_exists: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM blobs WHERE sha256 = ?1",
            params![protected_sha],
            |row| row.get(0),
        )
        .expect("query protected blob");
    assert_eq!(
        protected_exists, 1,
        "blob referenced by unrecognized future display JSON must not be prematurely GC'd"
    );

    let prune_report = store
        .prune_sessions_at(
            &PrunePolicy {
                older_than_ms: Some(1_000),
                ..PrunePolicy::default()
            },
            10_000,
        )
        .expect("prune_sessions should tolerate legacy and unknown display JSON");
    assert_eq!(prune_report.pruned_sessions.len(), 1);
    assert_eq!(prune_report.pruned_sessions[0].id, "s-prune");
}

fn seed_legacy_and_unknown_display_fixture(
    store: &SessionStore,
    orphan_sha: &str,
    protected_sha: &str,
) {
    store
        .create_session("s-keep", "Legacy display session", TEST_MODEL, "/work")
        .expect("create kept session");
    store
        .create_session("s-prune", "Prunable session", TEST_MODEL, "/work")
        .expect("create prunable session");

    let legacy_display = indoc! {r#"
        {
            "kind": "subagent_notifications",
            "notifications": [
                {
                    "agent_name": "worker-1",
                    "description": "Audit attachments",
                    "status": "completed",
                    "summary": "Checked \"blob_ref\" handling",
                    "detail": "Mentioned \"blob_ref\" in output."
                }
            ]
        }
    "#};
    let unknown_display = indoc! {r#"
        {
            "kind": "future_widget",
            "attachment": {
                "kind": "blob_ref",
                "sha256": "2222222222222222222222222222222222222222222222222222222222222222",
                "size_bytes": 4
            }
        }
    "#};

    store
        .conn
        .execute(
            indoc! {r#"
                INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
                VALUES (?1, 0, 'user', '[{"type":"text","text":"legacy"}]', '[]', ?2, 1000),
                       (?1, 1, 'user', '[{"type":"text","text":"unknown"}]', '[]', ?3, 1001)
            "#},
            params!["s-keep", legacy_display, unknown_display],
        )
        .expect("seed legacy and unknown display rows");
    store
        .conn
        .execute(
            indoc! {"
                INSERT INTO blobs (sha256, media_type, data, size_bytes, created_at)
                VALUES (?1, 'text/plain', X'6869', 2, 1000),
                       (?2, 'text/plain', X'74657374', 4, 1001)
            "},
            params![orphan_sha, protected_sha],
        )
        .expect("seed orphan and future-display-referenced blobs");
    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 100 WHERE id = 's-prune'",
            [],
        )
        .expect("backdate prunable session");
    store
        .conn
        .execute(
            "UPDATE sessions SET updated_at = 9000 WHERE id = 's-keep'",
            [],
        )
        .expect("set kept session timestamp");
}

#[test]
fn add_session_cost_micros_accumulates_and_errors_for_missing_session() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let created = store
        .create_session("s-cost", "Cost tracking", TEST_MODEL, "/work")
        .expect("create session");
    assert_eq!(created.cost_micros, None);

    store
        .add_session_cost_micros("s-cost", 12_500)
        .expect("record first spend");
    store
        .add_session_cost_micros("s-cost", 7_500)
        .expect("record second spend");

    let fetched = store
        .get_session("s-cost")
        .expect("fetch session")
        .expect("session exists");
    assert_eq!(fetched.cost_micros, Some(20_000));
    assert_eq!(fetched.updated_at, created.updated_at);

    let err = store
        .add_session_cost_micros("s-missing", 1_000)
        .expect_err("reject missing session");
    assert!(matches!(err, SessionError::NotFound { id } if id == "s-missing"));
}

#[test]
fn archive_state_inherits_to_descendants_and_blocks_child_unarchive() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("root", "Root", TEST_MODEL, "/work")
        .expect("create root");
    store
        .create_child_session("child", "Child", TEST_MODEL, "/work", "root")
        .expect("create child");
    store
        .create_child_session("grandchild", "Grandchild", TEST_MODEL, "/work", "child")
        .expect("create grandchild");
    store
        .create_session("other", "Other", TEST_MODEL, "/work")
        .expect("create other");

    store.archive_session("root").expect("archive root");

    let active_ids: Vec<String> = store
        .list_sessions(SessionArchiveFilter::Active)
        .expect("list active")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(active_ids, vec!["other"]);

    let mut archived_ids: Vec<String> = store
        .list_session_summaries(SessionArchiveFilter::Archived)
        .expect("list archived summaries")
        .into_iter()
        .map(|s| s.id)
        .collect();
    archived_ids.sort();
    assert_eq!(archived_ids, vec!["child", "grandchild", "root"]);

    let page = store
        .list_sessions_page(Some("/work"), None, 10, SessionArchiveFilter::Active)
        .expect("list active page");
    assert_eq!(
        page.sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["other"]
    );

    assert_eq!(store.archived_ancestor_id("root").unwrap(), None);
    assert_eq!(
        store.archived_ancestor_id("child").unwrap().as_deref(),
        Some("root")
    );
    assert_eq!(
        store.archived_ancestor_id("grandchild").unwrap().as_deref(),
        Some("root")
    );
    assert_eq!(store.archived_ancestor_id("other").unwrap(), None);
    assert_eq!(store.archived_ancestor_id("missing").unwrap(), None);

    let err = store
        .unarchive_session("grandchild")
        .expect_err("cannot unarchive descendant while ancestor is archived");
    assert!(matches!(
        err,
        SessionError::ArchivedAncestor { ref id, ref ancestor_id }
            if id == "grandchild" && ancestor_id == "root"
    ));

    let prune = store
        .prune_sessions_at(
            &PrunePolicy {
                archived_only: true,
                dry_run: true,
                ..PrunePolicy::default()
            },
            i64::MAX,
        )
        .expect("dry-run archived prune");
    assert!(prune.pruned_sessions.iter().all(|s| s.effectively_archived));
    let mut pruned_ids: Vec<String> = prune.pruned_sessions.into_iter().map(|s| s.id).collect();
    pruned_ids.sort();
    assert_eq!(pruned_ids, vec!["child", "grandchild", "root"]);

    store.unarchive_session("root").expect("unarchive root");
    assert_eq!(store.archived_ancestor_id("grandchild").unwrap(), None);
    assert_eq!(
        store
            .list_sessions(SessionArchiveFilter::Active)
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn append_message_and_turn_preserve_archived_state_under_archived_ancestor() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("root", "Root", TEST_MODEL, "/work")
        .expect("create root");
    store
        .create_child_session("child", "Child", TEST_MODEL, "/work", "root")
        .expect("create child");
    store.archive_session("child").expect("archive child");
    store.archive_session("root").expect("archive root");

    store
        .append_message("child", &Message::user("first"))
        .expect("append message under archived ancestor");
    assert!(
        store
            .get_session("child")
            .unwrap()
            .unwrap()
            .archived_at
            .is_some(),
        "append_message must not clear child archived_at while ancestor is archived"
    );
    assert!(
        store
            .get_session("root")
            .unwrap()
            .unwrap()
            .archived_at
            .is_some(),
        "append_message on child must not unarchive ancestor"
    );

    let turn = vec![Message::user("first"), Message::assistant("reply")];
    store
        .append_turn_messages("child", &turn, 1, false)
        .expect("append turn under archived ancestor");
    assert!(
        store
            .get_session("child")
            .unwrap()
            .unwrap()
            .archived_at
            .is_some(),
        "append_turn_messages must not clear child archived_at while ancestor is archived"
    );

    // Once the ancestor is unarchived, appending to a directly archived child unarchives it.
    store.unarchive_session("root").expect("unarchive root");
    store
        .append_message("child", &Message::user("after root unarchived"))
        .expect("append message after root unarchived");
    assert_eq!(
        store.get_session("child").unwrap().unwrap().archived_at,
        None
    );
}

#[test]
fn list_root_sessions_page_filters_before_limit_and_paginates_roots_only() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    for (ts, id) in [(1_000, "root-1"), (2_000, "root-2"), (3_000, "root-3")] {
        store
            .create_session(id, id, TEST_MODEL, "/work")
            .expect("create root");
        store.set_updated_at(id, ts).expect("set root timestamp");
    }
    for idx in 1..=5 {
        let child_id = format!("child-{idx}");
        store
            .create_child_session(&child_id, &child_id, TEST_MODEL, "/work", "root-1")
            .expect("create child");
        store
            .set_updated_at(&child_id, 10_000 + idx * 100)
            .expect("set child timestamp");
    }

    let page1 = store
        .list_root_sessions_page(Some("/work"), None, 2, SessionArchiveFilter::Active)
        .expect("first root page");
    assert_eq!(
        page1
            .sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["root-3", "root-2"]
    );
    let cursor = page1.next_cursor.expect("expected next cursor");

    let page2 = store
        .list_root_sessions_page(
            Some("/work"),
            Some(&cursor),
            2,
            SessionArchiveFilter::Active,
        )
        .expect("second root page");
    assert_eq!(
        page2
            .sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["root-1"]
    );
    assert_eq!(page2.next_cursor, None);
}

#[test]
fn open_readonly_reads_legacy_v1_database_with_compaction_and_blob() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy-v1.sqlite");
    seed_legacy_v1_db_with_blob(&db_path);

    let ro = SessionStore::open_readonly(&db_path).expect("open v1 readonly");
    let session = ro
        .get_session("s1")
        .expect("get_session")
        .expect("legacy v1 session exists");
    assert_eq!(session.cost_micros, None);
    assert_eq!(
        ro.list_sessions(SessionArchiveFilter::All)
            .expect("list_sessions")
            .len(),
        1
    );

    let loaded = ro.load_messages("s1").expect("load_messages");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].message.loaded_skills, Vec::<String>::new());
    assert_eq!(loaded[0].message.display, None);

    let latest = ro
        .latest_compaction("s1")
        .expect("latest_compaction")
        .expect("compaction exists");
    assert_eq!(latest.up_to_seq, 0);
    assert_eq!(latest.summary, "Prior summary");
    assert_eq!(latest.active_skills, Vec::<String>::new());
    assert_eq!(latest.archived_start_seq, None);
    assert_eq!(latest.modified_files, Vec::<String>::new());

    let epochs = ro.list_session_epochs("s1").expect("list_session_epochs");
    assert_eq!(epochs.len(), 2);
    assert!(!epochs[0].is_current);
    assert!(epochs[1].is_current);

    let active = ro.load_active_messages("s1").expect("load_active_messages");
    assert_eq!(active.len(), 2);
    assert_single_compaction_summary_wrapper(&active[0], "Prior summary");

    let (recent, _) = ro
        .load_recent_messages("s1", 5)
        .expect("load_recent_messages");
    assert_eq!(recent.len(), 2);
    assert_single_compaction_summary_wrapper(&recent[0], "Prior summary");
    assert_eq!(
        ro.load_epoch_messages("s1", 0, 1)
            .expect("load_epoch_messages")
            .len(),
        2
    );
    assert_eq!(
        ro.list_file_snapshots("s1")
            .expect("list_file_snapshots on v1"),
        Vec::new()
    );
    assert_eq!(
        ro.active_turn_file_change_counts("s1")
            .expect("active_turn_file_change_counts on v1"),
        ActiveTurnFileCounts {
            per_turn: vec![0],
            cumulative_from: vec![0],
            unlinked_count: 0,
        }
    );
    assert_eq!(
        ro.plan_file_restore("s1", RewindTarget::BeforeActiveUserTurn(0))
            .expect("plan_file_restore on v1"),
        FileRestorePlan::default()
    );
    assert_eq!(
        ro.plan_file_restore_for_unpersisted_turn("s1")
            .expect("plan_file_restore_for_unpersisted_turn on v1"),
        FileRestorePlan::default()
    );

    let report = ro
        .prune_sessions(&PrunePolicy {
            keep_latest: Some(0),
            dry_run: true,
            ..Default::default()
        })
        .expect("dry-run prune on legacy v1 db with blobs");
    assert_eq!(report.pruned_sessions.len(), 1);
    assert_eq!(report.pruned_blobs, 2);
}

fn seed_legacy_v1_db_with_blob(db_path: &Path) {
    let conn = Connection::open(db_path).expect("create v1 db");
    conn.execute_batch(indoc! {r#"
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
        VALUES ('s1', 'Legacy v1', 'test-model', '/work', 1000, 1000);
        INSERT INTO blobs (sha256, media_type, size_bytes, data, created_at)
        VALUES
            ('ref-blob', 'image/png', 4, X'89504E47', 1000),
            ('orphan-blob', 'image/png', 3, X'010203', 1000);
        INSERT INTO messages (session_id, seq, role, content, created_at)
        VALUES
            ('s1', 0, 'user', '[{"type":"text","text":"older"}]', 1000),
            ('s1', 1, 'user', '[{"type":"attachment","media_type":"image/png","source":{"kind":"blob_ref","sha256":"ref-blob","size_bytes":4}}]', 1001);
        INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
        VALUES ('s1', 0, '<compaction-summary>Prior summary</compaction-summary>', 'manual', 1001);
        PRAGMA user_version = 1;
    "#})
    .expect("seed v1 db");
}

fn assert_single_compaction_summary_wrapper(message: &Message, expected_body: &str) {
    let ContentBlock::Text { text } = &message.content[0] else {
        panic!("expected text compaction summary, got {message:?}");
    };
    assert!(text.contains(expected_body), "missing summary body: {text}");
    assert_eq!(
        text.matches("<compaction-summary>").count(),
        1,
        "legacy v1 compaction summary must not be double-wrapped: {text}"
    );
}

#[test]
fn add_session_cost_micros_saturates_at_i64_max() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s1", "Cost", TEST_MODEL, "/work")
        .expect("create session");

    store
        .add_session_cost_micros("s1", i64::MAX - 5)
        .expect("seed near max cost");
    store
        .add_session_cost_micros("s1", 100)
        .expect("saturate cost instead of promoting to REAL");

    let session = store
        .get_session("s1")
        .expect("get_session")
        .expect("session exists");
    assert_eq!(session.cost_micros, Some(i64::MAX));
}

#[test]
fn persist_compaction_rejects_concurrent_write_atomically() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("s1", "Atomic", TEST_MODEL, "/work")
        .expect("create session");
    store
        .append_message("s1", &Message::user("first"))
        .expect("append first");
    store
        .append_message("s1", &Message::assistant("concurrent reply"))
        .expect("append concurrent reply");

    let stale_history = vec![
        Message::user("first"),
        Message::assistant("stale reply"),
        Message::user("new tail"),
    ];
    let err = store
        .persist_compaction(
            "s1",
            &stale_history,
            Some(1),
            2,
            &CompactionInsert {
                summary: "Summary",
                trigger: "manual",
                ..Default::default()
            },
        )
        .expect_err("stale prefix must fail atomically");
    assert!(matches!(err, SessionError::ConcurrentWrite { .. }));

    // Neither new tail messages nor a compaction row may be written on conflict.
    assert_eq!(store.load_messages("s1").expect("load messages").len(), 2);
    assert_eq!(
        store.latest_compaction("s1").expect("latest compaction"),
        None
    );
}

#[test]
fn persist_compaction_rolls_back_tail_inserts_when_prefix_len_is_zero_or_out_of_range() {
    for compacted_prefix_len in [0usize, 10usize] {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("s1", "Rollback", TEST_MODEL, "/work")
            .expect("create session");
        store
            .append_message("s1", &Message::user("first"))
            .expect("append first");

        let pre_compaction = vec![
            Message::user("first"),
            Message::assistant("unpersisted tail"),
        ];
        let result = store
            .persist_compaction(
                "s1",
                &pre_compaction,
                Some(1),
                compacted_prefix_len,
                &CompactionInsert {
                    summary: "Summary",
                    trigger: "manual",
                    ..Default::default()
                },
            )
            .expect("invalid prefix length returns Ok(None)");
        assert_eq!(
            result, None,
            "compacted_prefix_len={compacted_prefix_len} must return None"
        );
        assert_eq!(
            store.load_messages("s1").expect("load messages").len(),
            1,
            "unpersisted tail message must be rolled back on Ok(None)"
        );
        assert_eq!(
            store.latest_compaction("s1").expect("latest compaction"),
            None
        );
    }
}

#[test]
fn migrates_pre_archived_at_databases_and_supports_writes() {
    for user_version in [1u32, 2u32] {
        let dir = tempdir().expect("create tempdir");
        let db_path = dir.path().join("sessions.db");
        seed_pre_archived_at_db(&db_path, user_version);

        let store = SessionStore::open(&db_path)
            .unwrap_or_else(|err| panic!("open v{user_version} db: {err}"));

        let index_exists: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_sessions_archived_updated_at'",
                [],
                |row| row.get(0),
            )
            .expect("check archived_at index");
        assert_eq!(
            index_exists, 1,
            "v{user_version}: missing idx_sessions_archived_updated_at"
        );

        let session = store
            .get_session("parent")
            .expect("get_session")
            .expect("session exists");
        assert_eq!(session.archived_at, None, "v{user_version}");

        store
            .append_message("parent", &Message::assistant("reply"))
            .unwrap_or_else(|err| panic!("v{user_version} append_message: {err}"));

        let turn_messages = vec![
            Message::user("initial"),
            Message::assistant("reply"),
            Message::user("follow-up"),
        ];
        store
            .append_turn_messages("parent", &turn_messages, 2, false)
            .unwrap_or_else(|err| panic!("v{user_version} append_turn_messages: {err}"));

        assert_eq!(
            store.load_messages("parent").expect("load messages").len(),
            3,
            "v{user_version}"
        );
    }
}

#[test]
fn open_readonly_supports_pre_archived_at_database() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("sessions.db");
    seed_pre_archived_at_db(&db_path, 2);

    let ro = SessionStore::open_readonly(&db_path).expect("open_readonly pre-archived_at db");

    let session = ro
        .get_session("parent")
        .expect("get_session")
        .expect("session exists");
    assert_eq!(session.archived_at, None);

    let active = ro
        .list_sessions(SessionArchiveFilter::Active)
        .expect("list_sessions Active");
    assert_eq!(active.len(), 2);
    assert!(active.iter().all(|s| s.archived_at.is_none()));

    let archived = ro
        .list_sessions(SessionArchiveFilter::Archived)
        .expect("list_sessions Archived");
    assert_eq!(archived, Vec::new());

    let all = ro
        .list_sessions(SessionArchiveFilter::All)
        .expect("list_sessions All");
    assert_eq!(all.len(), 2);

    let page = ro
        .list_sessions_page(None, None, 10, SessionArchiveFilter::Active)
        .expect("list_sessions_page Active");
    assert_eq!(page.sessions.len(), 2);

    let active_summaries = ro
        .list_session_summaries(SessionArchiveFilter::Active)
        .expect("list_session_summaries Active");
    assert_eq!(active_summaries.len(), 2);
    assert!(active_summaries.iter().all(|s| s.archived_at.is_none()));

    let archived_summaries = ro
        .list_session_summaries(SessionArchiveFilter::Archived)
        .expect("list_session_summaries Archived");
    assert_eq!(archived_summaries, Vec::new());

    let children = ro
        .list_child_sessions("parent")
        .expect("list_child_sessions");
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, "child");
    assert_eq!(children[0].archived_at, None);

    assert_eq!(
        ro.archived_ancestor_id("child")
            .expect("archived_ancestor_id"),
        None
    );

    let dry_all = ro
        .prune_sessions(&PrunePolicy {
            keep_latest: Some(0),
            dry_run: true,
            ..Default::default()
        })
        .expect("dry-run prune all on pre-archived_at db");
    assert_eq!(dry_all.pruned_sessions.len(), 2);
    assert!(
        dry_all
            .pruned_sessions
            .iter()
            .all(|s| !s.effectively_archived && s.archived_at.is_none())
    );

    let dry_archived = ro
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            dry_run: true,
            ..Default::default()
        })
        .expect("dry-run prune archived_only on pre-archived_at db");
    assert_eq!(dry_archived.pruned_sessions, Vec::new());
}

fn seed_pre_archived_at_db(db_path: &Path, user_version: u32) {
    let conn = Connection::open(db_path).expect("create pre-archived_at db");
    conn.execute_batch(&formatdoc! {r#"
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            model TEXT NOT NULL,
            working_dir TEXT NOT NULL,
            parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
            forked_from_seq INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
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
        VALUES ('parent', 'Parent session', '{TEST_MODEL}', '/work', 1000, 2000);
        INSERT INTO sessions (
            id, title, model, working_dir, parent_session_id, created_at, updated_at
        )
        VALUES ('child', 'Child session', '{TEST_MODEL}', '/work', 'parent', 1500, 1500);
        INSERT INTO messages (session_id, seq, role, content, created_at)
        VALUES ('parent', 0, 'user', '[{{"type":"text","text":"initial"}}]', 1000);
        PRAGMA user_version = {user_version};
    "#})
        .expect("seed pre-archived_at db");
}

#[tokio::test(flavor = "current_thread")]
async fn with_session_store_runs_on_blocking_thread_and_returns_results() {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let caller_thread = std::thread::current().id();

    let (worker_thread, created) = with_session_store(&store, |guard| {
        let thread = std::thread::current().id();
        let record = guard.create_session("async-1", "Async title", TEST_MODEL, "/work");
        (thread, record)
    })
    .await;

    assert_ne!(worker_thread, caller_thread);
    let record = created.expect("create session on blocking pool");
    assert_eq!(record.id, "async-1");
    assert_eq!(record.title, "Async title");

    let missing = with_session_store(&store, |guard| {
        guard.fork_session("missing", ForkPoint::Head)
    })
    .await;
    assert!(matches!(
        missing,
        Err(SessionError::NotFound { id }) if id == "missing"
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn with_session_store_propagates_panics() {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let panic_store = Arc::clone(&store);

    let err = tokio::spawn(async move {
        with_session_store(&panic_store, |_| -> () {
            panic!("session store closure exploded");
        })
        .await;
    })
    .await
    .expect_err("panic inside with_session_store must propagate");

    assert!(err.is_panic());
    let payload = err.into_panic();
    let msg = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    assert_eq!(msg, Some("session store closure exploded"));

    let created = with_session_store(&store, |guard| {
        guard.create_session("after-panic", "Recovered", TEST_MODEL, "/work")
    })
    .await
    .expect("follow-up with_session_store call must recover from poisoned mutex");
    assert_eq!(created.id, "after-panic");
}

#[test]
fn deleting_or_pruning_archived_parent_keeps_retained_children_archived() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    store
        .create_session("grandparent", "Grandparent", TEST_MODEL, "/work")
        .expect("create grandparent");
    store
        .create_child_session("parent", "Parent", TEST_MODEL, "/work", "grandparent")
        .expect("create parent");
    store
        .create_child_session("child", "Child", TEST_MODEL, "/work", "parent")
        .expect("create child");
    store
        .archive_session("grandparent")
        .expect("archive grandparent");
    let gp_archived_at = store
        .get_session("grandparent")
        .expect("get grandparent")
        .expect("grandparent exists")
        .archived_at
        .expect("grandparent archived_at");

    // Deleting an intermediate session inherits its archived ancestor's timestamp onto direct
    // children so detaching via ON DELETE SET NULL never silently unarchives them.
    assert!(store.delete_session("parent").expect("delete parent"));
    let child = store
        .get_session("child")
        .expect("get child")
        .expect("child retained");
    assert_eq!(child.parent_session_id, None);
    assert_eq!(child.archived_at, Some(gp_archived_at));
    assert_eq!(
        store
            .list_session_summaries(SessionArchiveFilter::Active)
            .expect("list active"),
        Vec::new()
    );

    // Pruning an archived parent while excluding its retained child also preserves archive status.
    store
        .create_session("prune-parent", "Prune parent", TEST_MODEL, "/work")
        .expect("create prune-parent");
    store
        .create_child_session(
            "prune-child",
            "Prune child",
            TEST_MODEL,
            "/work",
            "prune-parent",
        )
        .expect("create prune-child");
    store
        .archive_session("prune-parent")
        .expect("archive prune-parent");
    let parent_archived_at = store
        .get_session("prune-parent")
        .expect("get prune-parent")
        .expect("prune-parent exists")
        .archived_at
        .expect("prune-parent archived_at");

    let report = store
        .prune_sessions(&PrunePolicy {
            archived_only: true,
            exclude_session_ids: HashSet::from(["prune-child".to_owned()]),
            ..Default::default()
        })
        .expect("prune archived sessions");
    assert!(
        report
            .pruned_sessions
            .iter()
            .any(|s| s.id == "prune-parent")
    );

    let retained = store
        .get_session("prune-child")
        .expect("get prune-child")
        .expect("prune-child retained");
    assert_eq!(retained.parent_session_id, None);
    assert_eq!(retained.archived_at, Some(parent_archived_at));
    assert_eq!(
        store
            .list_session_summaries(SessionArchiveFilter::Active)
            .expect("list active after prune"),
        Vec::new()
    );
}
