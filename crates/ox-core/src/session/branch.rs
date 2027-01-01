//! Session rewind and forking operations.

use indoc::{formatdoc, indoc};
use ox_protocol::session::SessionForkPoint;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::{
    SessionError, SessionRecord, SessionStore, generate_session_id, is_user_turn, role_from_str,
    touch_session,
};
use crate::message::{ContentBlock, Message, Role};
use crate::sqlite::now_millis;

/// Point in a source session at which [`SessionStore::fork_session`] branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkPoint {
    /// Copy all messages from the source session.
    Head,
    /// Copy messages up to and including the given sequence number.
    Seq(i64),
    /// Copy messages up to and including the given sequence number, excluding any compaction
    /// boundary at that sequence number so it resumes in an active pre-compaction state.
    BeforeCompaction(i64),
    /// Copy messages up to and including the zero-based human user turn index.
    UserTurn(usize),
    /// Copy messages up to and including the zero-based active human user turn index
    /// (counting only turns after the latest compaction boundary, or all turns when no compaction
    /// exists).
    ActiveUserTurn(usize),
}

impl From<ForkPoint> for SessionForkPoint {
    fn from(point: ForkPoint) -> Self {
        match point {
            ForkPoint::Head => Self::Head,
            ForkPoint::Seq(seq) => Self::Seq { seq },
            ForkPoint::BeforeCompaction(seq) => Self::BeforeCompaction { seq },
            ForkPoint::UserTurn(turn_index) => Self::UserTurn { turn_index },
            ForkPoint::ActiveUserTurn(turn_index) => Self::ActiveUserTurn { turn_index },
        }
    }
}

impl From<SessionForkPoint> for ForkPoint {
    fn from(point: SessionForkPoint) -> Self {
        match point {
            SessionForkPoint::Head => Self::Head,
            SessionForkPoint::Seq { seq } => Self::Seq(seq),
            SessionForkPoint::BeforeCompaction { seq } => Self::BeforeCompaction(seq),
            SessionForkPoint::UserTurn { turn_index } => Self::UserTurn(turn_index),
            SessionForkPoint::ActiveUserTurn { turn_index } => Self::ActiveUserTurn(turn_index),
        }
    }
}

/// Target position for [`SessionStore::rewind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindTarget {
    /// Keep the message with this row identifier and delete all subsequent messages.
    Message(i64),
    /// Keep the zero-based human user turn and delete all subsequent messages.
    AfterUserTurn(usize),
    /// Delete the zero-based human user turn and all subsequent messages.
    BeforeUserTurn(usize),
    /// Delete the zero-based active human user turn (counting only turns after the latest
    /// compaction boundary, or all turns when no compaction exists) and all subsequent messages.
    BeforeActiveUserTurn(usize),
}

impl SessionStore {
    /// Rewinds `session_id` to `target`, deleting subsequent messages (and the target turn itself
    /// for [`RewindTarget::BeforeUserTurn`] and [`RewindTarget::BeforeActiveUserTurn`]), pruning
    /// superseded compactions, and bumping the session's `updated_at` timestamp. Tool-result-only
    /// user messages are excluded from user turn counts. Returns the number of deleted message
    /// rows.
    pub fn rewind(&self, session_id: &str, target: RewindTarget) -> Result<usize, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let (target_seq, delete_target) = resolve_rewind_target(&tx, session_id, target)?;

        let (messages_sql, compactions_sql, snapshots_sql) = if delete_target {
            (
                "DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2",
                "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq >= ?2",
                "DELETE FROM file_snapshots WHERE session_id = ?1 AND (turn_seq >= ?2 OR turn_seq IS NULL)",
            )
        } else {
            (
                "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
                "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq > ?2",
                "DELETE FROM file_snapshots WHERE session_id = ?1 AND (turn_seq > ?2 OR turn_seq IS NULL)",
            )
        };
        let deleted = tx.execute(messages_sql, params![session_id, target_seq])?;
        tx.execute(compactions_sql, params![session_id, target_seq])?;
        tx.execute(snapshots_sql, params![session_id, target_seq])?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Creates a new session forked from `source_id` at `at`, copying metadata and messages up to
    /// that point and returning the newly created [`SessionRecord`].
    ///
    /// Content-addressed blob references are preserved without duplicating rows in `blobs`.
    /// Tool-result-only user messages are excluded from [`ForkPoint::UserTurn`] counts.
    pub fn fork_session(
        &self,
        source_id: &str,
        at: ForkPoint,
    ) -> Result<SessionRecord, SessionError> {
        self.fork_session_with_title(source_id, at, None)
    }

    /// Creates a new session forked from `source_id` at `at`, optionally overriding the forked
    /// session's `title` inside the atomic fork transaction.
    ///
    /// When `title` is `None`, the source session's title is copied verbatim.
    pub fn fork_session_with_title(
        &self,
        source_id: &str,
        at: ForkPoint,
        title: Option<&str>,
    ) -> Result<SessionRecord, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        let source: Option<(String, String, String)> = tx
            .query_row(
                "SELECT title, model, working_dir FROM sessions WHERE id = ?1",
                params![source_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((source_title, model, working_dir)) = source else {
            return Err(SessionError::NotFound {
                id: source_id.to_owned(),
            });
        };
        let title = title.map_or(source_title, str::to_owned);

        let (up_to_seq, exclude_boundary_compaction) = match at {
            ForkPoint::Head => (None, false),
            ForkPoint::Seq(seq) => (Some(seq), false),
            ForkPoint::BeforeCompaction(seq) => (Some(seq), true),
            ForkPoint::UserTurn(idx) => (
                Some(resolve_user_turn_seq(&tx, source_id, idx, false)?),
                false,
            ),
            ForkPoint::ActiveUserTurn(idx) => (
                Some(resolve_user_turn_seq(&tx, source_id, idx, true)?),
                false,
            ),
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
                INSERT INTO messages (
                    session_id, seq, role, content, loaded_skills, display, created_at
                )
                SELECT ?1, seq, role, content, loaded_skills, display, created_at
                FROM messages
                WHERE session_id = ?2 AND (?3 IS NULL OR seq <= ?3)
                ORDER BY seq ASC
            "},
            params![new_id, source_id, up_to_seq],
        )?;

        if let Some(limit) = effective_seq {
            copy_forked_compactions(&tx, source_id, &new_id, limit, exclude_boundary_compaction)?;
            tx.execute(
                indoc! {"
                    INSERT INTO file_snapshots (
                        session_id, turn_seq, tool_call_id, path, existed,
                        pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                        post_sha256, created_at
                    )
                    SELECT
                        ?1, turn_seq, tool_call_id, path, existed,
                        pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                        post_sha256, created_at
                    FROM file_snapshots
                    WHERE session_id = ?2 AND turn_seq IS NOT NULL AND turn_seq <= ?3
                    ORDER BY id ASC
                "},
                params![new_id, source_id, limit],
            )?;
        }

        tx.commit()?;
        Ok(SessionRecord {
            id: new_id,
            title,
            model,
            working_dir,
            parent_session_id: Some(source_id.to_owned()),
            forked_from_seq: effective_seq,
            created_at: now,
            updated_at: now,
            archived_at: None,
            cost_micros: None,
        })
    }
}

pub(super) fn resolve_rewind_target(
    tx: &Transaction<'_>,
    session_id: &str,
    target: RewindTarget,
) -> Result<(i64, bool), SessionError> {
    match target {
        RewindTarget::Message(message_id) => {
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
            Ok((target_seq, false))
        }

        RewindTarget::AfterUserTurn(user_turn_index) => Ok((
            resolve_user_turn_seq(tx, session_id, user_turn_index, false)?,
            false,
        )),

        RewindTarget::BeforeUserTurn(user_turn_index) => Ok((
            resolve_user_turn_seq(tx, session_id, user_turn_index, false)?,
            true,
        )),

        RewindTarget::BeforeActiveUserTurn(user_turn_index) => Ok((
            resolve_user_turn_seq(tx, session_id, user_turn_index, true)?,
            true,
        )),
    }
}

fn copy_forked_compactions(
    tx: &Transaction<'_>,
    source_id: &str,
    new_id: &str,
    limit: i64,
    exclude_boundary_compaction: bool,
) -> Result<(), SessionError> {
    let cmp = if exclude_boundary_compaction {
        "<"
    } else {
        "<="
    };
    let sql = formatdoc! {"
        INSERT INTO compactions (
            session_id, up_to_seq, summary, trigger, active_skills,
            archived_start_seq, archived_end_seq, active_skills_block,
            subagent_outputs, modified_files, read_files, created_at
        )
        SELECT
            ?1, up_to_seq, summary, trigger, active_skills,
            archived_start_seq, archived_end_seq, active_skills_block,
            subagent_outputs, modified_files, read_files, created_at
        FROM compactions
        WHERE session_id = ?2 AND up_to_seq {cmp} ?3
        ORDER BY id ASC
    "};
    tx.execute(&sql, params![new_id, source_id, limit])?;
    Ok(())
}

pub(super) fn list_user_turn_sequences(
    conn: &Connection,
    session_id: &str,
    active_only: bool,
) -> Result<Vec<i64>, SessionError> {
    let min_seq: Option<i64> = if active_only {
        conn.query_row(
            "SELECT up_to_seq FROM compactions WHERE session_id = ?1 ORDER BY up_to_seq DESC, id DESC LIMIT 1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };

    let mut stmt = conn.prepare(indoc! {"
        SELECT seq, role, content
        FROM messages
        WHERE session_id = ?1 AND (?2 IS NULL OR seq > ?2)
        ORDER BY seq ASC
    "})?;
    let rows = stmt.query_map(params![session_id, min_seq], |row| {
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
        if is_user_turn(&Message::new(role, content)) {
            sequences.push(seq);
        }
    }
    Ok(sequences)
}

fn resolve_user_turn_seq(
    tx: &Transaction<'_>,
    session_id: &str,
    user_turn_index: usize,
    active_only: bool,
) -> Result<i64, SessionError> {
    let sequences = list_user_turn_sequences(tx, session_id, active_only)?;
    sequences
        .get(user_turn_index)
        .copied()
        .ok_or_else(|| SessionError::InvalidRewindTarget {
            session_id: session_id.to_owned(),
            user_turn_index,
            available_turns: sequences.len(),
        })
}
