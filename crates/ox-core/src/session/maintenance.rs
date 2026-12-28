//! Session retention pruning, orphan attachment blob garbage collection, and SQLite compaction.

use std::collections::HashSet;

use indoc::{formatdoc, indoc};
use rusqlite::{Transaction, TransactionBehavior, params};

use super::schema::SchemaCaps;
use super::{
    EFFECTIVE_ARCHIVED_CTE, SessionArchiveFilter, SessionError, SessionStore,
    decode_message_display,
};
use crate::message::{AttachmentSource, ContentBlock};
use crate::sqlite::{now_millis, sqlite_file_sizes};

/// Retention criteria and safety guards for [`SessionStore::prune_sessions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunePolicy {
    /// Delete sessions with `updated_at < now_ms - older_than_ms`.
    pub older_than_ms: Option<i64>,
    /// Retain at least the `N` most recently updated sessions within the candidate scope.
    pub keep_latest: Option<usize>,
    /// When `true`, only effectively archived sessions (directly archived or descended from an
    /// archived ancestor) are eligible for pruning.
    pub archived_only: bool,
    /// When `true`, compute the prune report without modifying the database.
    pub dry_run: bool,
    /// Session identifiers that must never be pruned (for example currently live sessions).
    pub exclude_session_ids: HashSet<String>,
}

/// Metadata for a single session selected or deleted by [`SessionStore::prune_sessions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedSession {
    /// Unique session identifier.
    pub id: String,
    /// Human-readable session title.
    pub title: String,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at: i64,
    /// Archival timestamp in Unix epoch milliseconds, or `None` when not directly archived.
    pub archived_at: Option<i64>,
    /// Whether this session is effectively archived (directly or via an archived ancestor).
    pub effectively_archived: bool,
    /// Number of persisted messages belonging to this session.
    pub message_count: usize,
}

/// Summary of sessions and orphaned attachment blobs matched or deleted by
/// [`SessionStore::prune_sessions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneReport {
    /// Whether the prune ran in dry-run mode without modifying the database.
    pub dry_run: bool,
    /// Sessions deleted (or matched in dry-run mode), ordered oldest first.
    pub pruned_sessions: Vec<PrunedSession>,
    /// Total persisted messages across `pruned_sessions`.
    pub pruned_messages: usize,
    /// Number of unreferenced attachment blobs deleted (or matched in dry-run mode).
    pub pruned_blobs: usize,
    /// Combined raw byte size of the unreferenced attachment blobs.
    pub reclaimed_blob_bytes: u64,
    /// Number of matching sessions skipped because they were listed in `exclude_session_ids`.
    pub skipped_excluded: usize,
}

/// Summary of unreferenced attachment blobs removed by [`SessionStore::gc_orphan_blobs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobGcReport {
    /// Number of orphaned blobs deleted.
    pub pruned_blobs: usize,
    /// Combined raw byte size of the deleted blobs.
    pub reclaimed_bytes: u64,
}

/// Before / after on-disk size metrics returned by [`SessionStore::vacuum`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumReport {
    /// Main database file size in bytes before vacuuming (`0` for in-memory stores).
    pub before_db_bytes: u64,
    /// WAL sidecar file size in bytes before vacuuming (`0` when absent or in-memory).
    pub before_wal_bytes: u64,
    /// Main database file size in bytes after vacuuming (`0` for in-memory stores).
    pub after_db_bytes: u64,
    /// WAL sidecar file size in bytes after checkpoint truncation (`0` when absent or in-memory).
    pub after_wal_bytes: u64,
}

impl VacuumReport {
    /// Combined main database and WAL size in bytes before vacuuming.
    #[must_use]
    pub const fn before_total_bytes(&self) -> u64 {
        self.before_db_bytes.saturating_add(self.before_wal_bytes)
    }

    /// Combined main database and WAL size in bytes after vacuuming and WAL truncation.
    #[must_use]
    pub const fn after_total_bytes(&self) -> u64 {
        self.after_db_bytes.saturating_add(self.after_wal_bytes)
    }

    /// Total bytes reclaimed across the main database file and WAL sidecar.
    #[must_use]
    pub const fn reclaimed_bytes(&self) -> u64 {
        self.before_total_bytes()
            .saturating_sub(self.after_total_bytes())
    }
}

impl SessionStore {
    /// Transactionally prunes sessions matching `policy` using the current wall-clock time, and
    /// garbage-collects unreferenced attachment blobs.
    pub fn prune_sessions(&self, policy: &PrunePolicy) -> Result<PruneReport, SessionError> {
        self.prune_sessions_at(policy, now_millis())
    }

    /// Transactionally prunes sessions matching `policy` relative to `now_ms`, and
    /// garbage-collects unreferenced attachment blobs.
    ///
    /// Sessions listed in `policy.exclude_session_ids` are never deleted. When `policy.dry_run`
    /// is `true`, no rows are deleted and the returned [`PruneReport`] reflects the exact rows
    /// that would be removed.
    pub fn prune_sessions_at(
        &self,
        policy: &PrunePolicy,
        now_ms: i64,
    ) -> Result<PruneReport, SessionError> {
        if policy.older_than_ms.is_none() && policy.keep_latest.is_none() && !policy.archived_only {
            return Err(SessionError::EmptyPrunePolicy);
        }

        let cutoff_ms = policy
            .older_than_ms
            .map(|age_ms| now_ms.saturating_sub(age_ms.max(0)));
        let behavior = if policy.dry_run {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        };
        let tx = Transaction::new_unchecked(&self.conn, behavior)?;

        let scoped_sessions = load_scoped_sessions(&tx, policy.archived_only, &self.schema)?;
        let skip_latest = policy.keep_latest.unwrap_or(0);
        let mut candidates = Vec::new();
        let mut skipped_excluded = 0usize;

        for (index, session) in scoped_sessions.into_iter().enumerate() {
            if index < skip_latest {
                continue;
            }
            if let Some(cutoff) = cutoff_ms
                && session.updated_at >= cutoff
            {
                continue;
            }
            if policy.exclude_session_ids.contains(&session.id) {
                skipped_excluded += 1;
                continue;
            }
            candidates.push(session);
        }

        // Present oldest pruned sessions first.
        candidates.reverse();

        let candidate_ids: HashSet<&str> = candidates.iter().map(|s| s.id.as_str()).collect();
        let orphan_blobs = find_orphan_blobs(&tx, &candidate_ids, &self.schema)?;

        if !policy.dry_run {
            {
                let mut delete_session = tx.prepare("DELETE FROM sessions WHERE id = ?1")?;
                for session in &candidates {
                    delete_session.execute(params![&session.id])?;
                }
            }
            {
                let mut delete_blob = tx.prepare("DELETE FROM blobs WHERE sha256 = ?1")?;
                for (sha256, _) in &orphan_blobs {
                    delete_blob.execute(params![sha256])?;
                }
            }
            tx.commit()?;
        }

        let pruned_messages = candidates.iter().map(|s| s.message_count).sum();
        let pruned_blobs = orphan_blobs.len();
        let reclaimed_blob_bytes = orphan_blobs
            .iter()
            .fold(0u64, |acc, (_, size)| acc.saturating_add(*size));

        Ok(PruneReport {
            dry_run: policy.dry_run,
            pruned_sessions: candidates,
            pruned_messages,
            pruned_blobs,
            reclaimed_blob_bytes,
            skipped_excluded,
        })
    }

    /// Transactionally removes all rows in `blobs` that are no longer referenced by any persisted
    /// message.
    pub fn gc_orphan_blobs(&self) -> Result<BlobGcReport, SessionError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let empty: HashSet<&str> = HashSet::new();
        let orphan_blobs = find_orphan_blobs(&tx, &empty, &self.schema)?;

        {
            let mut delete_blob = tx.prepare("DELETE FROM blobs WHERE sha256 = ?1")?;
            for (sha256, _) in &orphan_blobs {
                delete_blob.execute(params![sha256])?;
            }
        }
        tx.commit()?;

        let reclaimed_bytes = orphan_blobs
            .iter()
            .fold(0u64, |acc, (_, size)| acc.saturating_add(*size));

        Ok(BlobGcReport {
            pruned_blobs: orphan_blobs.len(),
            reclaimed_bytes,
        })
    }

    /// Runs `VACUUM` followed by `PRAGMA wal_checkpoint(TRUNCATE)` and returns before / after
    /// on-disk size metrics.
    pub fn vacuum(&self) -> Result<VacuumReport, SessionError> {
        let (before_db_bytes, before_wal_bytes) =
            self.path.as_deref().map_or((0, 0), sqlite_file_sizes);

        self.conn.execute_batch("VACUUM;")?;
        let _checkpoint: (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;

        let (after_db_bytes, after_wal_bytes) =
            self.path.as_deref().map_or((0, 0), sqlite_file_sizes);

        Ok(VacuumReport {
            before_db_bytes,
            before_wal_bytes,
            after_db_bytes,
            after_wal_bytes,
        })
    }
}

fn load_scoped_sessions(
    tx: &Transaction<'_>,
    archived_only: bool,
    schema: &SchemaCaps,
) -> Result<Vec<PrunedSession>, SessionError> {
    let has_archived_at = schema.has_archived_at();
    let cte = if has_archived_at {
        EFFECTIVE_ARCHIVED_CTE
    } else {
        ""
    };
    let filter = if archived_only {
        SessionArchiveFilter::Archived
    } else {
        SessionArchiveFilter::All
    };
    let predicate = filter.sql_predicate_for(true, has_archived_at);
    let archived_at_expr = if has_archived_at {
        "s.archived_at"
    } else {
        "NULL"
    };
    let effectively_archived_expr = if has_archived_at {
        "s.id IN (SELECT id FROM effective_archived)"
    } else {
        "0"
    };
    let sql = formatdoc! {"
        {cte}SELECT s.id, s.title, s.updated_at, {archived_at_expr},
               (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
               {effectively_archived_expr}
        FROM sessions s
        WHERE {predicate}
        ORDER BY s.updated_at DESC, s.id ASC
    "};

    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        let count: i64 = row.get(4)?;
        let effectively_archived: bool = row.get(5)?;
        Ok(PrunedSession {
            id: row.get(0)?,
            title: row.get(1)?,
            updated_at: row.get(2)?,
            archived_at: row.get(3)?,
            effectively_archived,
            message_count: usize::try_from(count).unwrap_or(0),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(SessionError::from)
}

fn find_orphan_blobs(
    tx: &Transaction<'_>,
    pruned_session_ids: &HashSet<&str>,
    schema: &SchemaCaps,
) -> Result<Vec<(String, u64)>, SessionError> {
    let blobs: Vec<(String, u64)> = {
        let mut stmt = tx.prepare("SELECT sha256, size_bytes FROM blobs ORDER BY sha256 ASC")?;
        let rows = stmt.query_map([], |row| {
            let sha256: String = row.get(0)?;
            let size_bytes: i64 = row.get(1)?;
            Ok((sha256, u64::try_from(size_bytes).unwrap_or(0)))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if blobs.is_empty() {
        return Ok(Vec::new());
    }

    let mut referenced = HashSet::new();
    {
        let mut stmt = tx.prepare(indoc! {r#"
            SELECT session_id, content
            FROM messages
            WHERE instr(content, '"blob_ref"') > 0
        "#})?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (session_id, content_json) = row?;
            if pruned_session_ids.contains(session_id.as_str()) {
                continue;
            }
            let blocks: Vec<ContentBlock> = serde_json::from_str(&content_json)?;
            collect_blob_refs(&blocks, &mut referenced);
        }
    }
    if schema.has_message_display {
        let mut stmt = tx.prepare(indoc! {r#"
            SELECT session_id, display
            FROM messages
            WHERE display IS NOT NULL AND instr(display, '"blob_ref"') > 0
        "#})?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (session_id, display_json) = row?;
            if pruned_session_ids.contains(session_id.as_str()) {
                continue;
            }
            if let Some(display) = decode_message_display(&session_id, Some(&display_json)) {
                if let Some(blocks) = display.as_user_prompt() {
                    collect_blob_refs(blocks, &mut referenced);
                }
            } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(&display_json) {
                collect_json_blob_refs(&value, &mut referenced);
            }
        }
    }
    if schema.has_file_snapshots {
        let mut stmt = tx.prepare(indoc! {"
            SELECT session_id, pre_blob_sha256
            FROM file_snapshots
            WHERE pre_blob_sha256 IS NOT NULL
        "})?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (session_id, sha256) = row?;
            if pruned_session_ids.contains(session_id.as_str()) {
                continue;
            }
            referenced.insert(sha256);
        }
    }

    Ok(blobs
        .into_iter()
        .filter(|(sha256, _)| !referenced.contains(sha256))
        .collect())
}

fn collect_blob_refs(blocks: &[ContentBlock], referenced: &mut HashSet<String>) {
    for block in blocks {
        if let ContentBlock::Attachment {
            source: AttachmentSource::BlobRef { sha256, .. },
            ..
        } = block
        {
            referenced.insert(sha256.clone());
        }
    }
}

fn collect_json_blob_refs(value: &serde_json::Value, referenced: &mut HashSet<String>) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_blob_refs(item, referenced);
            }
        }
        serde_json::Value::Object(map) => {
            if map.get("kind").and_then(serde_json::Value::as_str) == Some("blob_ref")
                && let Some(sha256) = map.get("sha256").and_then(serde_json::Value::as_str)
            {
                referenced.insert(sha256.to_owned());
            }
            for child in map.values() {
                collect_json_blob_refs(child, referenced);
            }
        }
        _ => {}
    }
}
