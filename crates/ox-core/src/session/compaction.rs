//! Compaction record persistence and chronological epoch projection.

use indoc::{formatdoc, indoc};
use ox_protocol::display::sanitize_single_line_checked;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::schema::SchemaCaps;
use super::{
    CompactionRecord, SessionEpoch, SessionError, SessionStore, StoredMessage, decode_message_rows,
    insert_message_row, is_user_turn, load_active_history_with_compaction, messages_match,
    touch_and_unarchive_if_eligible, touch_session,
};
use crate::compaction::CompactedSubagentOutput;
use crate::message::{ContentBlock, Message};
use crate::sqlite::now_millis;

const MAX_PREVIEW_CHARS: usize = 80;

/// Structured fields persisted for a new compaction boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionInsert<'a> {
    /// Plain Markdown compaction summary body.
    pub summary: &'a str,
    /// Compaction trigger (`"manual"` or `"auto"`).
    pub trigger: &'a str,
    /// Host-tracked on-demand skills carried forward.
    pub active_skills: &'a [String],
    /// Pre-formatted `<active-skills>` XML block carried forward, if any.
    pub active_skills_block: Option<&'a str>,
    /// Inclusive `(start_seq, end_seq)` range covered by the archived transcript.
    pub archived_seq_range: Option<(i64, i64)>,
    /// Preserved non-error subagent outputs.
    pub subagent_outputs: &'a [CompactedSubagentOutput],
    /// Sorted file paths modified during compacted turns.
    pub modified_files: &'a [String],
    /// Sorted file paths read (and not modified) during compacted turns.
    pub read_files: &'a [String],
}

impl SessionStore {
    /// Records a non-destructive compaction summary covering messages up to and including
    /// `up_to_seq`, bumping the session's `updated_at` timestamp.
    pub fn record_compaction(
        &self,
        session_id: &str,
        up_to_seq: i64,
        summary: &str,
        trigger: &str,
    ) -> Result<CompactionRecord, SessionError> {
        self.record_compaction_structured(
            session_id,
            up_to_seq,
            &CompactionInsert {
                summary,
                trigger,
                ..Default::default()
            },
        )
    }

    /// Records a non-destructive compaction boundary with full structured metadata covering
    /// messages up to and including `up_to_seq`, bumping the session's `updated_at` timestamp.
    pub fn record_compaction_structured(
        &self,
        session_id: &str,
        up_to_seq: i64,
        insert: &CompactionInsert<'_>,
    ) -> Result<CompactionRecord, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        touch_session(&tx, session_id, now)?;
        let record = insert_compaction_row(&tx, session_id, up_to_seq, insert, now)?;
        tx.commit()?;
        Ok(record)
    }

    /// Atomically validates the persisted active prefix against `pre_compaction_messages`, appends
    /// any unpersisted messages, calculates `up_to_seq` and `archived_seq_range`, and records the
    /// structured compaction boundary inside one immediate SQLite transaction.
    ///
    /// Returns `Ok(None)` when no prior compaction exists and `compacted_prefix_len` exceeds the
    /// persisted message count, and returns [`SessionError::ConcurrentWrite`] when the persisted
    /// active history diverged from `pre_compaction_messages`.
    pub fn persist_compaction(
        &self,
        session_id: &str,
        pre_compaction_messages: &[Message],
        persisted_prefix_len: Option<usize>,
        compacted_prefix_len: usize,
        insert: &CompactionInsert<'_>,
    ) -> Result<Option<CompactionRecord>, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            });
        }

        let (persisted_active, latest_compaction) =
            load_active_history_with_compaction(&tx, session_id, &self.schema)?;
        let persisted_len = persisted_active.len();
        let prefix_conflict = persisted_prefix_len.is_some_and(|expected| persisted_len < expected)
            || persisted_len > pre_compaction_messages.len()
            || !persisted_active
                .iter()
                .zip(pre_compaction_messages)
                .all(|(lhs, rhs)| messages_match(lhs, rhs));
        if prefix_conflict {
            return Err(SessionError::ConcurrentWrite {
                session_id: session_id.to_owned(),
                expected_prefix_len: persisted_prefix_len.unwrap_or(pre_compaction_messages.len()),
                actual_len: persisted_len,
            });
        }

        let new_messages = &pre_compaction_messages[persisted_len..];
        if new_messages.is_empty() {
            touch_session(&tx, session_id, now)?;
        } else {
            touch_and_unarchive_if_eligible(&tx, session_id, now)?;
            let start_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )?;
            for (seq, message) in (start_seq..).zip(new_messages) {
                _ = insert_message_row(&tx, session_id, seq, message, now)?;
            }
        }

        let sequences: Vec<i64> = {
            let mut stmt =
                tx.prepare("SELECT seq FROM messages WHERE session_id = ?1 ORDER BY seq ASC")?;
            let rows = stmt.query_map(params![session_id], |row| row.get::<_, i64>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let up_to_seq = if let Some(prev) = latest_compaction {
            // Active history had [prev_summary, ...stored[seq > prev.up_to_seq]].
            // `compacted_prefix_len` includes the leading summary message at index 0.
            let tail_count = compacted_prefix_len.saturating_sub(1);
            if tail_count == 0 {
                prev.up_to_seq
            } else {
                sequences
                    .iter()
                    .copied()
                    .filter(|&seq| seq > prev.up_to_seq)
                    .nth(tail_count - 1)
                    .unwrap_or(prev.up_to_seq)
            }
        } else {
            let idx = compacted_prefix_len.saturating_sub(1);
            let Some(&seq) = sequences.get(idx) else {
                tx.commit()?;
                return Ok(None);
            };
            seq
        };

        let start_seq = sequences.first().copied().unwrap_or(0);
        let mut resolved_insert = insert.clone();
        resolved_insert.archived_seq_range = Some((start_seq, up_to_seq));
        let record = insert_compaction_row(&tx, session_id, up_to_seq, &resolved_insert, now)?;
        tx.commit()?;
        Ok(Some(record))
    }

    /// Returns the most recent compaction record for `session_id`, if any.
    pub fn latest_compaction(
        &self,
        session_id: &str,
    ) -> Result<Option<CompactionRecord>, SessionError> {
        latest_compaction_conn(&self.conn, session_id, &self.schema)
    }

    /// Lists chronological conversation epochs for `session_id` from `compactions` and `messages`.
    ///
    /// Returns an empty vector when `session_id` has no persisted messages, a single current epoch
    /// when no compaction records exist, or `[Epoch 1, ..., Epoch k, Current]` when compacted with
    /// post-compaction messages.
    pub fn list_session_epochs(&self, session_id: &str) -> Result<Vec<SessionEpoch>, SessionError> {
        let messages = self.load_messages(session_id)?;
        if messages.is_empty() {
            return Ok(Vec::new());
        }

        let select_cols = self.schema.compaction_select_columns();
        let sql = formatdoc! {"
            SELECT {select_cols}
            FROM compactions
            WHERE session_id = ?1
            ORDER BY up_to_seq ASC, id ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt.query_map(params![session_id], read_compaction_row)?;
        let mut raw_compactions = Vec::new();
        for row in raw_rows {
            raw_compactions.push(decode_compaction_row(row?)?);
        }

        let mut compactions: Vec<CompactionRecord> = Vec::new();
        for record in raw_compactions {
            if let Some(last) = compactions.last_mut()
                && last.up_to_seq == record.up_to_seq
            {
                *last = record;
            } else {
                compactions.push(record);
            }
        }

        let mut epochs = Vec::with_capacity(compactions.len() + 1);
        let mut cursor = 0usize;
        let mut prev_end: Option<i64> = None;

        for compaction in &compactions {
            let end =
                cursor + messages[cursor..].partition_point(|m| m.seq <= compaction.up_to_seq);
            let slice = &messages[cursor..end];
            cursor = end;

            let start_seq = slice
                .first()
                .map_or_else(|| prev_end.map_or(0, |lo| lo + 1), |m| m.seq);
            let end_seq = slice.last().map_or(compaction.up_to_seq, |m| m.seq);
            epochs.push(SessionEpoch {
                epoch_index: epochs.len() + 1,
                start_seq,
                end_seq,
                is_current: false,
                message_count: slice.len(),
                created_at: compaction.created_at,
                first_user_preview: first_user_turn_preview(slice),
                summary_preview: compact_preview(&compaction.summary),
            });
            prev_end = Some(compaction.up_to_seq);
        }

        let tail = &messages[cursor..];
        if let (Some(first), Some(last)) = (tail.first(), tail.last()) {
            epochs.push(SessionEpoch {
                epoch_index: epochs.len() + 1,
                start_seq: first.seq,
                end_seq: last.seq,
                is_current: true,
                message_count: tail.len(),
                created_at: last.created_at,
                first_user_preview: first_user_turn_preview(tail),
                summary_preview: None,
            });
        }

        Ok(epochs)
    }

    /// Loads raw persisted messages for `session_id` whose `seq` falls within
    /// `start_seq..=end_seq`, ordered by `seq` ascending.
    pub fn load_epoch_messages(
        &self,
        session_id: &str,
        start_seq: i64,
        end_seq: i64,
    ) -> Result<Vec<Message>, SessionError> {
        let loaded_skills_expr = self.schema.loaded_skills_expr();
        let display_expr = self.schema.display_expr();
        let sql = formatdoc! {"
            SELECT role, content, {loaded_skills_expr}, {display_expr}
            FROM messages
            WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3
            ORDER BY seq ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id, start_seq, end_seq], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        decode_message_rows(session_id, rows)
    }
}

fn insert_compaction_row(
    tx: &Transaction<'_>,
    session_id: &str,
    up_to_seq: i64,
    insert: &CompactionInsert<'_>,
    now: i64,
) -> Result<CompactionRecord, SessionError> {
    let active_skills_json = serde_json::to_string(insert.active_skills)?;
    let subagent_outputs_json = serde_json::to_string(insert.subagent_outputs)?;
    let modified_files_json = serde_json::to_string(insert.modified_files)?;
    let read_files_json = serde_json::to_string(insert.read_files)?;
    let archived_start_seq = insert.archived_seq_range.map(|(start, _)| start);
    let archived_end_seq = insert.archived_seq_range.map(|(_, end)| end);

    tx.execute(
        indoc! {"
            INSERT INTO compactions (
                session_id, up_to_seq, summary, trigger, active_skills,
                archived_start_seq, archived_end_seq, active_skills_block,
                subagent_outputs, modified_files, read_files, created_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
        "},
        params![
            session_id,
            up_to_seq,
            insert.summary,
            insert.trigger,
            active_skills_json,
            archived_start_seq,
            archived_end_seq,
            insert.active_skills_block,
            subagent_outputs_json,
            modified_files_json,
            read_files_json,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();

    Ok(CompactionRecord {
        id,
        session_id: session_id.to_owned(),
        up_to_seq,
        summary: insert.summary.to_owned(),
        trigger: insert.trigger.to_owned(),
        active_skills: insert.active_skills.to_vec(),
        archived_start_seq,
        archived_end_seq,
        active_skills_block: insert.active_skills_block.map(ToOwned::to_owned),
        subagent_outputs: insert.subagent_outputs.to_vec(),
        modified_files: insert.modified_files.to_vec(),
        read_files: insert.read_files.to_vec(),
        created_at: now,
    })
}

pub(super) fn latest_compaction_conn(
    conn: &Connection,
    session_id: &str,
    schema: &SchemaCaps,
) -> Result<Option<CompactionRecord>, SessionError> {
    let select_cols = schema.compaction_select_columns();
    let sql = formatdoc! {"
        SELECT {select_cols}
        FROM compactions
        WHERE session_id = ?1
        ORDER BY up_to_seq DESC, id DESC
        LIMIT 1
    "};
    let raw = conn
        .query_row(&sql, params![session_id], read_compaction_row)
        .optional()?;
    raw.map(decode_compaction_row).transpose()
}

struct RawCompactionRow {
    id: i64,
    session_id: String,
    up_to_seq: i64,
    summary: String,
    trigger: String,
    active_skills_raw: String,
    archived_start_seq: Option<i64>,
    archived_end_seq: Option<i64>,
    active_skills_block: Option<String>,
    subagent_outputs_raw: String,
    modified_files_raw: String,
    read_files_raw: String,
    created_at: i64,
}

fn read_compaction_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCompactionRow> {
    Ok(RawCompactionRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        up_to_seq: row.get(2)?,
        summary: row.get(3)?,
        trigger: row.get(4)?,
        active_skills_raw: row.get(5)?,
        archived_start_seq: row.get(6)?,
        archived_end_seq: row.get(7)?,
        active_skills_block: row.get(8)?,
        subagent_outputs_raw: row.get(9)?,
        modified_files_raw: row.get(10)?,
        read_files_raw: row.get(11)?,
        created_at: row.get(12)?,
    })
}

fn decode_compaction_row(row: RawCompactionRow) -> Result<CompactionRecord, SessionError> {
    let active_skills: Vec<String> = serde_json::from_str(&row.active_skills_raw)?;
    let subagent_outputs: Vec<CompactedSubagentOutput> =
        serde_json::from_str(&row.subagent_outputs_raw)?;
    let modified_files: Vec<String> = serde_json::from_str(&row.modified_files_raw)?;
    let read_files: Vec<String> = serde_json::from_str(&row.read_files_raw)?;
    Ok(CompactionRecord {
        id: row.id,
        session_id: row.session_id,
        up_to_seq: row.up_to_seq,
        summary: row.summary,
        trigger: row.trigger,
        active_skills,
        archived_start_seq: row.archived_start_seq,
        archived_end_seq: row.archived_end_seq,
        active_skills_block: row.active_skills_block,
        subagent_outputs,
        modified_files,
        read_files,
        created_at: row.created_at,
    })
}

fn first_user_turn_preview(messages: &[StoredMessage]) -> Option<String> {
    let user_msg = messages.iter().find(|m| is_user_turn(&m.message))?;
    let mut parts = Vec::new();
    for block in user_msg.message.display_content() {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    compact_preview(&parts.join(" "))
}

fn compact_preview(text: &str) -> Option<String> {
    sanitize_single_line_checked(text, MAX_PREVIEW_CHARS).0
}
