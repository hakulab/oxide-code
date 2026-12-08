//! Session rewind and forking operations.

use indoc::indoc;
use rusqlite::{OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::{
    SessionError, SessionRecord, SessionStore, generate_session_id, is_user_turn, role_from_str,
    touch_session,
};
use crate::message::{ContentBlock, Message, Role};
use crate::sqlite::now_millis;

impl SessionStore {
    /// Rewinds `session_id` to `message_id`, deleting all messages with a greater `seq` and bumping
    /// the session's `updated_at` timestamp. Returns the number of deleted rows.
    pub fn rewind_to_message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<usize, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let target_seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM messages WHERE session_id = ?1 AND id = ?2",
                params![session_id, message_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(target_seq) = target_seq else {
            return Err(SessionError::MessageNotFound {
                session_id: session_id.to_owned(),
                message_id,
            });
        };

        let deleted = tx.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
            params![session_id, target_seq],
        )?;
        tx.execute(
            "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq > ?2",
            params![session_id, target_seq],
        )?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Rewinds `session_id` to the zero-based `user_turn_index`, deleting all messages after that
    /// user turn and bumping the session's `updated_at` timestamp. Tool-result-only user messages
    /// are excluded from the turn count. Returns the number of deleted rows.
    pub fn rewind_to_user_turn(
        &self,
        session_id: &str,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_turn_inner(session_id, user_turn_index, false)
    }

    /// Rewinds `session_id` to before the zero-based `user_turn_index`, deleting that user turn and
    /// all subsequent messages and bumping the session's `updated_at` timestamp. Tool-result-only
    /// user messages are excluded from the turn count. Returns the number of deleted rows.
    pub fn rewind_before_user_turn(
        &self,
        session_id: &str,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_turn_inner(session_id, user_turn_index, true)
    }

    fn rewind_user_turn_inner(
        &self,
        session_id: &str,
        user_turn_index: usize,
        delete_target: bool,
    ) -> Result<usize, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let target_seq = resolve_user_turn_seq(&tx, session_id, user_turn_index)?;

        let (messages_sql, compactions_sql) = if delete_target {
            (
                "DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2",
                "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq >= ?2",
            )
        } else {
            (
                "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
                "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq > ?2",
            )
        };
        let deleted = tx.execute(messages_sql, params![session_id, target_seq])?;
        tx.execute(compactions_sql, params![session_id, target_seq])?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Creates a new session forked from `source_id`, copying metadata and all messages up to and
    /// including `up_to_seq` (or all messages when `up_to_seq` is `None`).
    ///
    /// Content-addressed blob references are preserved without duplicating rows in `blobs`.
    /// Returns the newly created session identifier.
    pub fn fork_session(
        &self,
        source_id: &str,
        up_to_seq: Option<i64>,
    ) -> Result<String, SessionError> {
        self.fork_session_record(source_id, up_to_seq)
            .map(|record| record.id)
    }

    /// Creates a new session forked from `session_id` up to and including `up_to_seq` and returns
    /// the newly created [`SessionRecord`].
    pub fn fork_session_at_seq(
        &self,
        session_id: &str,
        up_to_seq: i64,
    ) -> Result<SessionRecord, SessionError> {
        self.fork_session_record(session_id, Some(up_to_seq))
    }

    fn fork_session_record(
        &self,
        source_id: &str,
        up_to_seq: Option<i64>,
    ) -> Result<SessionRecord, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let record = fork_session_in_tx(&tx, source_id, up_to_seq, now)?;
        tx.commit()?;
        Ok(record)
    }

    /// Creates a new session forked from `source_id` at the zero-based human `user_turn_index`.
    ///
    /// Tool-result-only user messages are excluded from the turn count. Returns the newly created
    /// session identifier.
    pub fn fork_session_at_user_turn(
        &self,
        source_id: &str,
        user_turn_index: usize,
    ) -> Result<String, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            params![source_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(SessionError::NotFound {
                id: source_id.to_owned(),
            });
        }
        let target_seq = resolve_user_turn_seq(&tx, source_id, user_turn_index)?;
        let record = fork_session_in_tx(&tx, source_id, Some(target_seq), now)?;
        tx.commit()?;
        Ok(record.id)
    }
}

fn resolve_user_turn_seq(
    tx: &Transaction<'_>,
    session_id: &str,
    user_turn_index: usize,
) -> Result<i64, SessionError> {
    let mut stmt = tx.prepare(indoc! {"
        SELECT seq, role, content
        FROM messages
        WHERE session_id = ?1
        ORDER BY seq ASC
    "})?;
    let rows = stmt.query_map(params![session_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut sequences = Vec::new();
    for row in rows {
        let (seq, role_raw, content_raw) = row?;
        let role = role_from_str(&role_raw)?;
        if role != Role::User {
            continue;
        }
        let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
        if is_user_turn(&Message { role, content }) {
            sequences.push(seq);
        }
    }

    sequences
        .get(user_turn_index)
        .copied()
        .ok_or_else(|| SessionError::InvalidRewindTarget {
            session_id: session_id.to_owned(),
            user_turn_index,
            available_turns: sequences.len(),
        })
}

fn fork_session_in_tx(
    tx: &Transaction<'_>,
    source_id: &str,
    up_to_seq: Option<i64>,
    now: i64,
) -> Result<SessionRecord, SessionError> {
    let source: Option<(String, String, String)> = tx
        .query_row(
            "SELECT title, model, working_dir FROM sessions WHERE id = ?1",
            params![source_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((title, model, working_dir)) = source else {
        return Err(SessionError::NotFound {
            id: source_id.to_owned(),
        });
    };

    let effective_seq: Option<i64> = tx.query_row(
        "SELECT MAX(seq) FROM messages WHERE session_id = ?1 AND (?2 IS NULL OR seq <= ?2)",
        params![source_id, up_to_seq],
        |row| row.get(0),
    )?;

    let new_id = generate_session_id();
    tx.execute(
        indoc! {"
            INSERT INTO sessions (
                id, title, model, working_dir, parent_session_id, forked_from_seq,
                created_at, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        "},
        params![
            new_id,
            title,
            model,
            working_dir,
            source_id,
            effective_seq,
            now,
            now
        ],
    )?;

    tx.execute(
        indoc! {"
            INSERT INTO messages (session_id, seq, role, content, created_at)
            SELECT ?1, seq, role, content, created_at
            FROM messages
            WHERE session_id = ?2 AND (?3 IS NULL OR seq <= ?3)
            ORDER BY seq ASC
        "},
        params![new_id, source_id, up_to_seq],
    )?;

    if let Some(limit) = effective_seq {
        tx.execute(
            indoc! {"
                INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
                SELECT ?1, up_to_seq, summary, trigger, created_at
                FROM compactions
                WHERE session_id = ?2 AND up_to_seq <= ?3
                ORDER BY id ASC
            "},
            params![new_id, source_id, limit],
        )?;
    }

    Ok(SessionRecord {
        id: new_id,
        title,
        model,
        working_dir,
        parent_session_id: Some(source_id.to_owned()),
        forked_from_seq: effective_seq,
        created_at: now,
        updated_at: now,
    })
}
