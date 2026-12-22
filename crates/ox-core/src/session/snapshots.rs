//! Pre-edit file snapshot ingestion, turn linkage, restore planning, and atomic disk restore.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, Permissions};
use std::io::{self, Read as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use indoc::indoc;
use ox_protocol::plugin::FileChangeSnapshot;
use rusqlite::{OptionalExtension as _, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};

use super::branch::{RewindTarget, resolve_rewind_target};
use super::schema::sha256_hex;
use super::{SessionError, SessionStore, is_user_turn, role_from_str};
use crate::message::{ContentBlock, Message, Role};
use crate::sqlite::now_millis;

const STREAM_HASH_BUF_BYTES: usize = 64 * 1024;
const PRE_SNAPSHOT_MEDIA_TYPE: &str = "application/octet-stream";

/// Persisted pre-edit snapshot record stored in `file_snapshots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSnapshotRecord {
    /// Auto-incrementing row identifier.
    pub id: i64,
    /// Owning session identifier.
    pub session_id: String,
    /// Sequence number of the assistant message containing `tool_call_id`, or `None` while
    /// unlinked.
    pub turn_seq: Option<i64>,
    /// Tool call identifier that produced this snapshot.
    pub tool_call_id: String,
    /// Canonical path of the mutated file on disk.
    pub path: PathBuf,
    /// Whether the file existed prior to the mutation.
    pub existed: bool,
    /// Lowercase hex SHA-256 digest of the pre-edit bytes in `blobs`, if captured.
    pub pre_blob_sha256: Option<String>,
    /// Pre-edit file size in bytes when the file existed.
    pub pre_size_bytes: Option<u64>,
    /// Pre-edit permission mode bits when the file existed.
    pub pre_mode: Option<u32>,
    /// Whether the pre-edit file exceeded the snapshot size limit and was not captured.
    pub oversized: bool,
    /// Lowercase hex SHA-256 digest of the committed post-edit bytes.
    pub post_sha256: String,
    /// Insertion timestamp in Unix epoch milliseconds.
    pub created_at: i64,
}

/// Per-turn and cumulative distinct file change counts for active user turns in a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveTurnFileCounts {
    /// Number of distinct files modified during each active user turn.
    pub per_turn: Vec<usize>,
    /// Number of distinct files modified from each active user turn through the end of the
    /// session (including any unlinked snapshots).
    pub cumulative_from: Vec<usize>,
}

/// Restore operation planned for a single coalesced file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOp {
    /// Delete a file that did not exist before the first rewound edit.
    DeleteCreated,
    /// Skip a file whose pre-edit content exceeded the snapshot size limit.
    SkipOversized {
        /// Pre-edit file size in bytes, if recorded.
        pre_size_bytes: Option<u64>,
    },
    /// Restore pre-edit file bytes from the content-addressed blob store.
    RestoreContent {
        /// Lowercase hex SHA-256 digest in `blobs`.
        pre_blob_sha256: String,
        /// Pre-edit file permission mode bits to restore.
        pre_mode: Option<u32>,
    },
}

/// External filesystem drift detected between the last tracked edit and the current disk state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreConflict {
    /// Current file contents do not match the last recorded post-edit SHA-256 digest.
    ModifiedExternally {
        /// Expected digest recorded after the last tracked edit.
        expected_sha256: String,
        /// Actual digest currently on disk.
        actual_sha256: String,
    },
    /// File was removed externally after the last tracked edit.
    DeletedExternally,
}

/// Planned restore action and conflict check result for a single file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFileRestore {
    /// Canonical file path on disk.
    pub path: PathBuf,
    /// Coalesced restore operation.
    pub op: RestoreOp,
    /// Post-edit SHA-256 digest recorded by the latest snapshot for this path.
    pub expected_post_sha256: String,
    /// Detected external drift conflict, if any.
    pub conflict: Option<RestoreConflict>,
}

/// Coalesced restore plan produced for a rewind target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRestorePlan {
    /// Per-file restore entries sorted by path.
    pub entries: Vec<PlannedFileRestore>,
    /// Shell commands executed via `bash` in the rewound turn range that are not undone
    /// automatically.
    pub bash_commands: Vec<String>,
}

impl FileRestorePlan {
    /// Returns `true` when no tracked file changes exist in the rewind range.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of entries with detected external conflicts.
    #[must_use]
    pub fn conflict_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.conflict.is_some())
            .count()
    }

    /// Returns `true` when at least one entry has a detected external conflict.
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        self.conflict_count() > 0
    }
}

/// Policy controlling how [`SessionStore::execute_file_restore`] handles external conflicts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Skip files with external modifications or deletions and restore only clean files.
    #[default]
    SkipConflicting,
    /// Overwrite or delete conflicting files regardless of external changes.
    OverwriteConflicting,
}

/// Outcome of applying a single [`PlannedFileRestore`] entry on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRestoreOutcome {
    /// Restored pre-edit bytes to disk.
    Restored,
    /// Deleted a file that had been created during the rewound turns.
    Deleted,
    /// Skipped because the pre-edit file exceeded the snapshot size limit.
    SkippedOversized,
    /// Skipped due to external drift under [`ConflictPolicy::SkipConflicting`].
    SkippedConflict(RestoreConflict),
    /// Failed to apply the filesystem change.
    Failed(String),
}

/// Per-file result entry in [`FileRestoreReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRestoreEntryReport {
    /// Canonical file path.
    pub path: PathBuf,
    /// Restore outcome for this path.
    pub outcome: FileRestoreOutcome,
}

/// Summary of disk operations performed by [`SessionStore::execute_file_restore`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRestoreReport {
    /// Per-file restore outcomes.
    pub entries: Vec<FileRestoreEntryReport>,
    /// `bash` commands executed in the rewound turn range that were not undone.
    pub bash_commands: Vec<String>,
}

impl FileRestoreReport {
    /// Number of files restored to pre-edit contents.
    #[must_use]
    pub fn restored_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.outcome, FileRestoreOutcome::Restored))
            .count()
    }

    /// Number of newly created files deleted.
    #[must_use]
    pub fn deleted_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.outcome, FileRestoreOutcome::Deleted))
            .count()
    }

    /// Number of files skipped due to external conflicts.
    #[must_use]
    pub fn skipped_conflict_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.outcome, FileRestoreOutcome::SkippedConflict(_)))
            .count()
    }

    /// Number of files skipped because their pre-edit contents exceeded the snapshot size limit.
    #[must_use]
    pub fn skipped_oversized_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.outcome, FileRestoreOutcome::SkippedOversized))
            .count()
    }

    /// Number of files whose restore operation failed.
    #[must_use]
    pub fn failed_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.outcome, FileRestoreOutcome::Failed(_)))
            .count()
    }
}

impl SessionStore {
    /// Ingests staged pre-edit file snapshots for `tool_call_id` into `session_id`.
    ///
    /// Deduplicates captured pre-edit bytes into the `blobs` table by SHA-256 and records each
    /// snapshot row with `turn_seq = NULL` until the owning assistant message is persisted.
    pub fn record_file_snapshots(
        &self,
        session_id: &str,
        tool_call_id: &str,
        snapshots: &[FileChangeSnapshot],
    ) -> Result<usize, SessionError> {
        if snapshots.is_empty() {
            return Ok(0);
        }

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

        let mut inserted = 0usize;
        for snapshot in snapshots {
            let (pre_blob_sha256, pre_size_bytes) = if snapshot.existed && !snapshot.oversized {
                if let Some(staged_path) = &snapshot.staged_pre_path {
                    let raw = fs::read(staged_path).map_err(|source| SessionError::Io {
                        path: staged_path.clone(),
                        source,
                    })?;
                    let sha256 = sha256_hex(&raw);
                    let raw_len = u64::try_from(raw.len()).unwrap_or(u64::MAX);
                    let size_i64 = i64::try_from(raw.len()).unwrap_or(i64::MAX);
                    tx.execute(
                        indoc! {"
                            INSERT OR IGNORE INTO blobs (sha256, media_type, size_bytes, data, created_at)
                            VALUES (?1, ?2, ?3, ?4, ?5)
                        "},
                        params![sha256, PRE_SNAPSHOT_MEDIA_TYPE, size_i64, raw, now],
                    )?;
                    (Some(sha256), snapshot.pre_size_bytes.or(Some(raw_len)))
                } else {
                    (None, snapshot.pre_size_bytes)
                }
            } else {
                (None, snapshot.pre_size_bytes)
            };

            let path_str = snapshot.path.to_string_lossy();
            let existed_i64 = i64::from(snapshot.existed);
            let pre_size_i64 = pre_size_bytes.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
            let pre_mode_i64 = snapshot.pre_mode.map(i64::from);
            let oversized_i64 = i64::from(snapshot.oversized);

            tx.execute(
                indoc! {"
                    INSERT INTO file_snapshots (
                        session_id, turn_seq, tool_call_id, path, existed,
                        pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                        post_sha256, created_at
                    )
                    VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                "},
                params![
                    session_id,
                    tool_call_id,
                    path_str.as_ref(),
                    existed_i64,
                    pre_blob_sha256,
                    pre_size_i64,
                    pre_mode_i64,
                    oversized_i64,
                    snapshot.post_sha256,
                    now,
                ],
            )?;
            inserted += 1;
        }

        tx.commit()?;
        Ok(inserted)
    }

    /// Lists all persisted file snapshots for `session_id` in chronological order.
    pub fn list_file_snapshots(
        &self,
        session_id: &str,
    ) -> Result<Vec<FileSnapshotRecord>, SessionError> {
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT
                id, session_id, turn_seq, tool_call_id, path, existed,
                pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                post_sha256, created_at
            FROM file_snapshots
            WHERE session_id = ?1
            ORDER BY COALESCE(turn_seq, 9223372036854775807) ASC, id ASC
        "})?;
        let rows = stmt.query_map(params![session_id], map_snapshot_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Computes per-turn and cumulative distinct modified file counts for each active human user
    /// turn in `session_id` (after the latest compaction boundary, or across all turns when no
    /// compaction exists).
    pub fn active_turn_file_change_counts(
        &self,
        session_id: &str,
    ) -> Result<ActiveTurnFileCounts, SessionError> {
        let min_seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT up_to_seq FROM compactions WHERE session_id = ?1 ORDER BY up_to_seq DESC, id DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        let mut msg_stmt = self.conn.prepare(indoc! {"
            SELECT seq, role, content
            FROM messages
            WHERE session_id = ?1 AND (?2 IS NULL OR seq > ?2)
            ORDER BY seq ASC
        "})?;
        let msg_rows = msg_stmt.query_map(params![session_id, min_seq], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        let mut user_turn_sequences = Vec::new();
        for row in msg_rows {
            let (seq, role_raw, content_raw) = row?;
            let role = role_from_str(&role_raw)?;
            if role != Role::User {
                continue;
            }
            let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
            if is_user_turn(&Message { role, content }) {
                user_turn_sequences.push(seq);
            }
        }

        if user_turn_sequences.is_empty() {
            return Ok(ActiveTurnFileCounts::default());
        }

        let first_turn_seq = user_turn_sequences[0];
        let mut snap_stmt = self.conn.prepare(indoc! {"
            SELECT turn_seq, path
            FROM file_snapshots
            WHERE session_id = ?1 AND (turn_seq >= ?2 OR turn_seq IS NULL)
            ORDER BY COALESCE(turn_seq, 9223372036854775807) ASC, id ASC
        "})?;
        let snap_rows = snap_stmt.query_map(params![session_id, first_turn_seq], |row| {
            Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?))
        })?;

        let turn_count = user_turn_sequences.len();
        let mut per_turn_paths: Vec<BTreeSet<String>> = vec![BTreeSet::new(); turn_count];
        let mut unlinked_paths: BTreeSet<String> = BTreeSet::new();

        for row in snap_rows {
            let (turn_seq, path) = row?;
            match turn_seq {
                Some(seq) => {
                    let idx = user_turn_sequences
                        .partition_point(|&start| start <= seq)
                        .saturating_sub(1);
                    per_turn_paths[idx].insert(path);
                }
                None => {
                    unlinked_paths.insert(path);
                }
            }
        }

        let per_turn: Vec<usize> = per_turn_paths.iter().map(BTreeSet::len).collect();
        let mut cumulative_from = vec![0usize; turn_count];
        let mut running = unlinked_paths;
        for idx in (0..turn_count).rev() {
            running.extend(per_turn_paths[idx].iter().cloned());
            cumulative_from[idx] = running.len();
        }

        Ok(ActiveTurnFileCounts {
            per_turn,
            cumulative_from,
        })
    }

    /// Builds a coalesced [`FileRestorePlan`] for rewinding `session_id` to `target`.
    pub fn plan_file_restore(
        &self,
        session_id: &str,
        target: RewindTarget,
    ) -> Result<FileRestorePlan, SessionError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let (target_seq, delete_target) = resolve_rewind_target(&tx, session_id, target)?;

        let snapshots = load_snapshots_in_range(&tx, session_id, target_seq, delete_target)?;
        let bash_commands =
            load_bash_commands_in_range(&tx, session_id, target_seq, delete_target)?;
        tx.commit()?;

        let entries = build_planned_entries(&snapshots)?;
        Ok(FileRestorePlan {
            entries,
            bash_commands,
        })
    }

    /// Builds a coalesced [`FileRestorePlan`] for unlinked snapshots (`turn_seq IS NULL`) from an
    /// interrupted or unpersisted turn in `session_id`.
    pub fn plan_file_restore_for_unpersisted_turn(
        &self,
        session_id: &str,
    ) -> Result<FileRestorePlan, SessionError> {
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT
                id, session_id, turn_seq, tool_call_id, path, existed,
                pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                post_sha256, created_at
            FROM file_snapshots
            WHERE session_id = ?1 AND turn_seq IS NULL
            ORDER BY id ASC
        "})?;
        let snapshots = stmt
            .query_map(params![session_id], map_snapshot_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let entries = build_planned_entries(&snapshots)?;
        Ok(FileRestorePlan {
            entries,
            bash_commands: Vec::new(),
        })
    }

    /// Applies `plan` to disk according to `policy` and returns a per-file [`FileRestoreReport`].
    pub fn execute_file_restore(
        &self,
        plan: &FileRestorePlan,
        policy: ConflictPolicy,
    ) -> Result<FileRestoreReport, SessionError> {
        let mut entries = Vec::with_capacity(plan.entries.len());

        for entry in &plan.entries {
            if let Some(conflict) = &entry.conflict
                && policy == ConflictPolicy::SkipConflicting
            {
                entries.push(FileRestoreEntryReport {
                    path: entry.path.clone(),
                    outcome: FileRestoreOutcome::SkippedConflict(conflict.clone()),
                });
                continue;
            }

            let outcome = match &entry.op {
                RestoreOp::SkipOversized { .. } => FileRestoreOutcome::SkippedOversized,

                RestoreOp::DeleteCreated => match fs::remove_file(&entry.path) {
                    Ok(()) => FileRestoreOutcome::Deleted,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        FileRestoreOutcome::Deleted
                    }
                    Err(err) => FileRestoreOutcome::Failed(err.to_string()),
                },

                RestoreOp::RestoreContent {
                    pre_blob_sha256,
                    pre_mode,
                } => match self.get_blob(pre_blob_sha256)? {
                    Some(bytes) => match ox_sys::fs::atomic_write(&entry.path, &bytes) {
                        Ok(file) => {
                            if let Some(mode) = pre_mode {
                                match file.set_permissions(Permissions::from_mode(mode & 0o7777)) {
                                    Ok(()) => FileRestoreOutcome::Restored,
                                    Err(err) => FileRestoreOutcome::Failed(err.to_string()),
                                }
                            } else {
                                FileRestoreOutcome::Restored
                            }
                        }
                        Err(err) => FileRestoreOutcome::Failed(err.to_string()),
                    },
                    None => FileRestoreOutcome::Failed(format!(
                        "missing pre-edit snapshot blob {pre_blob_sha256}"
                    )),
                },
            };

            entries.push(FileRestoreEntryReport {
                path: entry.path.clone(),
                outcome,
            });
        }

        Ok(FileRestoreReport {
            entries,
            bash_commands: plan.bash_commands.clone(),
        })
    }
}

pub(super) fn link_message_snapshots(
    tx: &Transaction<'_>,
    session_id: &str,
    turn_seq: i64,
    message: &Message,
) -> Result<(), SessionError> {
    if message.role != Role::Assistant {
        return Ok(());
    }

    for block in &message.content {
        if let ContentBlock::ToolCall { id, .. } = block {
            tx.execute(
                indoc! {"
                    UPDATE file_snapshots
                    SET turn_seq = ?1
                    WHERE session_id = ?2 AND tool_call_id = ?3 AND turn_seq IS NULL
                "},
                params![turn_seq, session_id, id],
            )?;
        }
    }
    Ok(())
}

fn load_snapshots_in_range(
    tx: &Transaction<'_>,
    session_id: &str,
    target_seq: i64,
    delete_target: bool,
) -> Result<Vec<FileSnapshotRecord>, SessionError> {
    let sql = if delete_target {
        indoc! {"
            SELECT
                id, session_id, turn_seq, tool_call_id, path, existed,
                pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                post_sha256, created_at
            FROM file_snapshots
            WHERE session_id = ?1 AND (turn_seq >= ?2 OR turn_seq IS NULL)
            ORDER BY COALESCE(turn_seq, 9223372036854775807) ASC, id ASC
        "}
    } else {
        indoc! {"
            SELECT
                id, session_id, turn_seq, tool_call_id, path, existed,
                pre_blob_sha256, pre_size_bytes, pre_mode, oversized,
                post_sha256, created_at
            FROM file_snapshots
            WHERE session_id = ?1 AND (turn_seq > ?2 OR turn_seq IS NULL)
            ORDER BY COALESCE(turn_seq, 9223372036854775807) ASC, id ASC
        "}
    };

    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map(params![session_id, target_seq], map_snapshot_row)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(SessionError::from)
}

fn load_bash_commands_in_range(
    tx: &Transaction<'_>,
    session_id: &str,
    target_seq: i64,
    delete_target: bool,
) -> Result<Vec<String>, SessionError> {
    let sql = if delete_target {
        indoc! {"
            SELECT content
            FROM messages
            WHERE session_id = ?1 AND role = 'assistant' AND seq >= ?2
            ORDER BY seq ASC
        "}
    } else {
        indoc! {"
            SELECT content
            FROM messages
            WHERE session_id = ?1 AND role = 'assistant' AND seq > ?2
            ORDER BY seq ASC
        "}
    };

    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map(params![session_id, target_seq], |row| {
        row.get::<_, String>(0)
    })?;

    let mut commands = Vec::new();
    for row in rows {
        let content_raw = row?;
        let blocks: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
        for block in blocks {
            if let ContentBlock::ToolCall {
                name, arguments, ..
            } = block
                && name == "bash"
                && let Some(cmd) = arguments.get("command").and_then(serde_json::Value::as_str)
            {
                let trimmed = cmd.trim();
                if !trimmed.is_empty() {
                    commands.push(trimmed.to_owned());
                }
            }
        }
    }
    Ok(commands)
}

fn build_planned_entries(
    snapshots: &[FileSnapshotRecord],
) -> Result<Vec<PlannedFileRestore>, SessionError> {
    let mut coalesced: BTreeMap<PathBuf, (&FileSnapshotRecord, &FileSnapshotRecord)> =
        BTreeMap::new();
    for record in snapshots {
        coalesced
            .entry(record.path.clone())
            .and_modify(|(_, latest)| *latest = record)
            .or_insert((record, record));
    }

    let mut entries = Vec::with_capacity(coalesced.len());
    for (path, (earliest, latest)) in coalesced {
        let op = if !earliest.existed {
            RestoreOp::DeleteCreated
        } else if earliest.oversized {
            RestoreOp::SkipOversized {
                pre_size_bytes: earliest.pre_size_bytes,
            }
        } else if let Some(sha) = &earliest.pre_blob_sha256 {
            RestoreOp::RestoreContent {
                pre_blob_sha256: sha.clone(),
                pre_mode: earliest.pre_mode,
            }
        } else {
            RestoreOp::SkipOversized {
                pre_size_bytes: earliest.pre_size_bytes,
            }
        };

        let expected_post_sha256 = latest.post_sha256.clone();
        let conflict = match sha256_file_streaming(&path)? {
            Some(actual_sha256) if actual_sha256 == expected_post_sha256 => None,
            Some(actual_sha256) => Some(RestoreConflict::ModifiedExternally {
                expected_sha256: expected_post_sha256.clone(),
                actual_sha256,
            }),
            None => Some(RestoreConflict::DeletedExternally),
        };

        entries.push(PlannedFileRestore {
            path,
            op,
            expected_post_sha256,
            conflict,
        });
    }

    Ok(entries)
}

fn sha256_file_streaming(path: &Path) -> Result<Option<String>, SessionError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(SessionError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_HASH_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|source| SessionError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(hex, "{byte:02x}");
    }
    Ok(Some(hex))
}

fn map_snapshot_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileSnapshotRecord> {
    let path_str: String = row.get(4)?;
    let existed: i64 = row.get(5)?;
    let pre_size: Option<i64> = row.get(7)?;
    let pre_mode: Option<i64> = row.get(8)?;
    let oversized: i64 = row.get(9)?;
    Ok(FileSnapshotRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        turn_seq: row.get(2)?,
        tool_call_id: row.get(3)?,
        path: PathBuf::from(path_str),
        existed: existed != 0,
        pre_blob_sha256: row.get(6)?,
        pre_size_bytes: pre_size.and_then(|v| u64::try_from(v).ok()),
        pre_mode: pre_mode.and_then(|v| u32::try_from(v).ok()),
        oversized: oversized != 0,
        post_sha256: row.get(10)?,
        created_at: row.get(11)?,
    })
}

#[cfg(test)]
mod tests;
