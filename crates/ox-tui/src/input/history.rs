//! Persistent per-project composer prompt history backed by a private JSONL file.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ox_core::sqlite::now_millis;
use ox_sys::{fs as ox_fs, xdg};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::style::config::TuiHistoryConfig;

pub const HISTORY_FILENAME: &str = "history.jsonl";
const HISTORY_LOCK_FILENAME: &str = "history.lock";
const MIN_GLOBAL_CAP: usize = 5_000;

#[must_use]
pub fn default_history_store_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join(HISTORY_FILENAME))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PromptHistory {
    entries: Vec<String>,
    index: Option<usize>,
    draft: Option<String>,
}

impl PromptHistory {
    #[must_use]
    pub(crate) fn entries(&self) -> &[String] {
        &self.entries
    }

    #[must_use]
    pub(crate) fn draft(&self) -> Option<&str> {
        self.draft.as_deref()
    }

    pub(crate) fn replace_entries(&mut self, entries: Vec<String>) {
        self.entries = entries;
        self.reset_browsing();
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.reset_browsing();
    }

    /// Inserts `text` at the newest position with move-to-recent deduplication and trims oldest
    /// entries beyond `max_entries`.
    pub(crate) fn push(&mut self, text: String, max_entries: usize) {
        if max_entries == 0 {
            self.reset_browsing();
            return;
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry == &text) {
            _ = self.entries.remove(pos);
        }
        self.entries.push(text);
        if self.entries.len() > max_entries {
            let overflow = self.entries.len() - max_entries;
            _ = self.entries.drain(..overflow);
        }
        self.reset_browsing();
    }

    #[must_use]
    pub(crate) fn prev(&mut self, current_input: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        match self.index {
            None => {
                self.draft = Some(current_input.to_owned());
                let idx = self.entries.len() - 1;
                self.index = Some(idx);
                Some(self.entries[idx].clone())
            }

            Some(0) => None,

            Some(idx) => {
                let prev = idx - 1;
                self.index = Some(prev);
                Some(self.entries[prev].clone())
            }
        }
    }

    #[must_use]
    pub(crate) fn next(&mut self) -> Option<String> {
        let idx = self.index?;
        if idx + 1 < self.entries.len() {
            let next = idx + 1;
            self.index = Some(next);
            Some(self.entries[next].clone())
        } else {
            self.index = None;
            Some(self.draft.take().unwrap_or_default())
        }
    }

    pub(crate) fn reset_browsing(&mut self) {
        self.index = None;
        self.draft = None;
    }

    /// Scans history from most recent to oldest and returns the sanitized single-line suffix of
    /// the first entry that starts with `draft` and has a non-empty continuation.
    #[must_use]
    pub(crate) fn prefix_suggestion(&self, draft: &str) -> Option<String> {
        if draft.is_empty() {
            return None;
        }
        for entry in self.entries.iter().rev() {
            let Some(rest) = entry.strip_prefix(draft) else {
                continue;
            };
            if let Some(suffix) = sanitize_single_line_suffix(rest) {
                return Some(suffix);
            }
        }
        None
    }
}

/// Sanitizes a raw ghost-text suggestion for `draft` into a single-line suffix.
///
/// Strips `draft` when the provider returned a full draft completion, truncates before the first
/// newline, removes control characters, and drops empty results.
#[must_use]
pub(crate) fn sanitize_ghost_suffix(draft: &str, raw: &str) -> Option<String> {
    if draft.is_empty() {
        return None;
    }
    let suffix = raw.strip_prefix(draft).unwrap_or(raw);
    sanitize_single_line_suffix(suffix)
}

fn sanitize_single_line_suffix(raw: &str) -> Option<String> {
    let first_line = raw.split(['\n', '\r']).next().unwrap_or("");
    let stripped = crate::strip_ansi_and_controls(first_line);
    let cleaned: String = stripped.chars().filter(|ch| !ch.is_control()).collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistoryRecord {
    pub(crate) cwd: String,
    pub(crate) text: String,
    pub(crate) ts: i64,
}

/// Persistent per-project prompt history store coordinated by an exclusive lock file.
#[derive(Debug, Default)]
pub struct HistoryStore {
    path: Option<PathBuf>,
    in_memory: Vec<HistoryRecord>,
}

impl HistoryStore {
    #[must_use]
    pub fn open_default() -> Option<Self> {
        default_history_store_path().map(Self::open)
    }

    /// Creates the history file lazily on first write.
    #[must_use]
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            in_memory: Vec::new(),
        }
    }

    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            in_memory: Vec::new(),
        }
    }

    /// Loads deduplicated prompt history for `normalized_cwd` ordered oldest to newest.
    #[must_use]
    pub fn load_project(&self, normalized_cwd: &str, max_entries: usize) -> Vec<String> {
        if max_entries == 0 {
            return Vec::new();
        }
        let records = self.read_all_records();
        dedup_move_to_recent(
            records
                .iter()
                .filter(|record| record.cwd == normalized_cwd)
                .map(|record| record.text.as_str()),
            max_entries,
        )
    }

    /// Loads deduplicated prompt history across all projects ordered oldest to newest.
    #[must_use]
    pub fn load_all(&self, max_entries: usize) -> Vec<String> {
        if max_entries == 0 {
            return Vec::new();
        }
        let records = self.read_all_records();
        dedup_move_to_recent(
            records.iter().map(|record| record.text.as_str()),
            max_entries,
        )
    }

    /// Appends a prompt entry for `normalized_cwd`, compacting when per-project or global caps are
    /// exceeded. All I/O errors are logged at debug level and ignored.
    pub fn append(&mut self, normalized_cwd: &str, text: &str, config: &TuiHistoryConfig) {
        if !config.enabled
            || config.max_entries == 0
            || text.is_empty()
            || (config.ignore_space && text.starts_with(' '))
            || text.len() > config.max_entry_bytes
        {
            return;
        }
        let record = HistoryRecord {
            cwd: normalized_cwd.to_owned(),
            text: text.to_owned(),
            ts: now_millis() / 1_000,
        };

        let Some(path) = self.path.as_deref() else {
            self.in_memory.push(record);
            if needs_compaction(&self.in_memory, normalized_cwd, config.max_entries) {
                self.in_memory =
                    compact_records(std::mem::take(&mut self.in_memory), config.max_entries);
            }
            return;
        };

        with_exclusive_lock(path, || {
            let mut records = read_records_from_path(path)?;
            records.push(record.clone());
            if needs_compaction(&records, normalized_cwd, config.max_entries) {
                let compacted = compact_records(records, config.max_entries);
                let bytes = serialize_records(&compacted)?;
                ox_fs::atomic_write_private(path, &bytes)
            } else {
                append_single_record(path, &record)
            }
        });
    }

    /// Removes all persisted history entries belonging to `normalized_cwd`.
    pub fn clear_project(&mut self, normalized_cwd: &str) {
        let Some(path) = self.path.as_deref() else {
            self.in_memory.retain(|record| record.cwd != normalized_cwd);
            return;
        };
        if !path.exists() {
            return;
        }
        with_exclusive_lock(path, || {
            let mut records = read_records_from_path(path)?;
            records.retain(|record| record.cwd != normalized_cwd);
            let bytes = serialize_records(&records)?;
            ox_fs::atomic_write_private(path, &bytes)
        });
    }

    /// Removes all persisted history entries across every project.
    pub fn clear_all(&mut self) {
        let Some(path) = self.path.as_deref() else {
            self.in_memory.clear();
            return;
        };
        if !path.exists() {
            return;
        }
        with_exclusive_lock(path, || ox_fs::atomic_write_private(path, b""));
    }

    fn read_all_records(&self) -> Vec<HistoryRecord> {
        let Some(path) = self.path.as_deref() else {
            return self.in_memory.clone();
        };
        match read_records_from_path(path) {
            Ok(records) => records,
            Err(err) => {
                debug!(path = %path.display(), error = %err, "failed to read prompt history");
                Vec::new()
            }
        }
    }
}

/// Flattens a possibly multiline prompt into a single-line preview for reverse-search lists.
#[must_use]
pub(crate) fn format_history_preview(entry: &str) -> String {
    if !entry.contains(['\n', '\r']) {
        return entry.to_owned();
    }
    if entry.contains('\r') {
        entry
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', " ↵ ")
    } else {
        entry.replace('\n', " ↵ ")
    }
}

fn needs_compaction(records: &[HistoryRecord], cwd: &str, max_entries: usize) -> bool {
    if records.len() > global_history_cap(max_entries).saturating_mul(2) {
        return true;
    }
    let project_count = records.iter().filter(|record| record.cwd == cwd).count();
    project_count > max_entries.saturating_mul(2)
}

fn compact_records(records: Vec<HistoryRecord>, max_entries: usize) -> Vec<HistoryRecord> {
    let global_cap = global_history_cap(max_entries);
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut per_project: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::new();

    for record in records.into_iter().rev() {
        let count = per_project.entry(record.cwd.clone()).or_insert(0);
        if *count >= max_entries {
            continue;
        }
        if !seen.insert((record.cwd.clone(), record.text.clone())) {
            continue;
        }
        *count += 1;
        kept.push(record);
        if kept.len() >= global_cap {
            break;
        }
    }

    kept.reverse();
    kept
}

const fn global_history_cap(max_entries: usize) -> usize {
    let scaled = max_entries.saturating_mul(5);
    if scaled > MIN_GLOBAL_CAP {
        scaled
    } else {
        MIN_GLOBAL_CAP
    }
}

fn dedup_move_to_recent<'a>(
    items: impl DoubleEndedIterator<Item = &'a str>,
    max_entries: usize,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut newest_first = Vec::new();
    for text in items.rev() {
        if seen.insert(text) {
            newest_first.push(text.to_owned());
            if newest_first.len() >= max_entries {
                break;
            }
        }
    }
    newest_first.reverse();
    newest_first
}

fn with_exclusive_lock(path: &Path, op: impl FnOnce() -> io::Result<()>) {
    if let Err(err) = ox_fs::ensure_private_parent_dir(path) {
        debug!(path = %path.display(), error = %err, "failed to create prompt history directory");
        return;
    }
    let lock_path = lock_path_for(path);
    let lock = match ox_fs::open_private_lock_file(&lock_path) {
        Ok(file) => file,
        Err(err) => {
            debug!(path = %lock_path.display(), error = %err, "failed to open prompt history lock");
            return;
        }
    };
    if let Err(err) = lock.lock() {
        debug!(path = %lock_path.display(), error = %err, "failed to lock prompt history");
        return;
    }
    if let Err(err) = op() {
        debug!(path = %path.display(), error = %err, "failed to update prompt history");
    }
    _ = lock.unlock();
    drop(lock);
}

fn lock_path_for(path: &Path) -> PathBuf {
    path.with_file_name(HISTORY_LOCK_FILENAME)
}

fn read_records_from_path(path: &Path) -> io::Result<Vec<HistoryRecord>> {
    let Some(content) = ox_fs::read_optional(path)? else {
        return Ok(Vec::new());
    };
    let mut records = Vec::new();
    for (line_no, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<HistoryRecord>(trimmed) {
            Ok(record) => records.push(record),
            Err(err) => {
                debug!(
                    path = %path.display(),
                    line = line_no + 1,
                    error = %err,
                    "skipping malformed prompt history line"
                );
            }
        }
    }
    Ok(records)
}

fn append_single_record(path: &Path, record: &HistoryRecord) -> io::Result<()> {
    let mut line = serde_json::to_string(record)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    let mut file = ox_fs::open_private_append(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

fn serialize_records(records: &[HistoryRecord]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for record in records {
        serde_json::to_writer(&mut out, record)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::thread;

    use tempfile::TempDir;

    use super::{
        HistoryRecord, HistoryStore, PromptHistory, compact_records, format_history_preview,
        sanitize_ghost_suffix,
    };
    use crate::style::config::TuiHistoryConfig;

    fn test_config(max_entries: usize) -> TuiHistoryConfig {
        TuiHistoryConfig {
            enabled: true,
            max_entries,
            max_entry_bytes: 16_384,
            ignore_space: true,
        }
    }

    #[test]
    fn prompt_history_deduplicates_move_to_recent_and_browses_with_draft() {
        let mut history = PromptHistory::default();
        history.push("first".into(), 10);
        history.push("second".into(), 10);
        history.push("first".into(), 10);
        assert_eq!(history.entries(), &["second", "first"]);

        assert_eq!(history.prev("draft text"), Some("first".into()));
        assert_eq!(history.prev("ignored"), Some("second".into()));
        assert_eq!(history.prev("ignored"), None);
        assert_eq!(history.next(), Some("first".into()));
        assert_eq!(history.next(), Some("draft text".into()));
        assert_eq!(history.next(), None);

        // Overflow trims oldest entries, and max_entries == 0 is a no-op.
        let mut bounded = PromptHistory::default();
        bounded.push("ignored".into(), 0);
        assert_eq!(bounded.entries(), [] as [&str; 0]);
        for item in ["one", "two", "three", "four"] {
            bounded.push(item.into(), 2);
        }
        assert_eq!(bounded.entries(), &["three", "four"]);
    }

    #[test]
    fn store_persists_per_project_with_0600_perms_and_skips_corrupt_lines() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state").join("history.jsonl");
        let cfg = test_config(10);

        let mut store = HistoryStore::open(&path);
        store.append("/work/a", "alpha", &cfg);
        store.append("/work/b", "beta", &cfg);
        store.append("/work/a", "gamma", &cfg);
        store.append("/work/a", "alpha", &cfg);

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Inject malformed lines alongside valid JSONL.
        let mut raw = fs::read_to_string(&path).expect("read history");
        raw.push_str("{corrupt json\nnot-json\n");
        fs::write(&path, raw).expect("write corrupt lines");

        let reopened = HistoryStore::open(&path);
        assert_eq!(reopened.load_project("/work/a", 10), vec!["gamma", "alpha"]);
        assert_eq!(reopened.load_project("/work/b", 10), vec!["beta"]);
        assert_eq!(reopened.load_all(10), vec!["beta", "gamma", "alpha"]);
    }

    #[test]
    fn store_compacts_per_project_cap_and_clears_project_or_all() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("history.jsonl");
        let cfg = test_config(3);

        let mut store = HistoryStore::open(&path);
        for i in 1..=7 {
            store.append("/work/a", &format!("cmd-{i}"), &cfg);
        }
        store.append("/work/b", "other-1", &cfg);

        assert_eq!(
            store.load_project("/work/a", 10),
            vec!["cmd-5", "cmd-6", "cmd-7"]
        );
        assert_eq!(store.load_project("/work/b", 10), vec!["other-1"]);

        store.clear_project("/work/a");
        assert_eq!(store.load_project("/work/a", 10), Vec::<String>::new());
        assert_eq!(store.load_project("/work/b", 10), vec!["other-1"]);

        store.clear_all();
        assert_eq!(store.load_all(10), Vec::<String>::new());
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn compact_records_deduplicates_before_counting_per_project_cap() {
        let records = ["a", "b", "c", "a"]
            .into_iter()
            .enumerate()
            .map(|(i, text)| HistoryRecord {
                cwd: "/work/a".into(),
                text: text.into(),
                ts: i64::try_from(i).expect("index fits in i64"),
            })
            .collect();
        let compacted = compact_records(records, 3);
        let texts: Vec<&str> = compacted.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, vec!["b", "c", "a"]);
    }

    #[test]
    fn in_memory_store_enforces_ignore_space_caps_and_clears() {
        let cfg = test_config(2);
        let mut store = HistoryStore::in_memory();
        store.append("/work/a", " secret", &cfg);
        for item in ["a1", "a2", "a3", "a4", "a5"] {
            store.append("/work/a", item, &cfg);
        }
        store.append("/work/b", "b1", &cfg);

        assert_eq!(store.load_project("/work/a", 10), vec!["a4", "a5"]);
        assert_eq!(store.load_all(10), vec!["a4", "a5", "b1"]);

        store.clear_project("/work/a");
        assert_eq!(store.load_project("/work/a", 10), Vec::<String>::new());
        assert_eq!(store.load_project("/work/b", 10), vec!["b1"]);

        store.clear_all();
        assert_eq!(store.load_all(10), Vec::<String>::new());
    }

    #[test]
    fn store_handles_concurrent_appends_without_corruption() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("history.jsonl");
        let cfg = test_config(200);

        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let path = path.clone();
                thread::spawn(move || {
                    let mut store = HistoryStore::open(path);
                    for i in 0..25 {
                        store.append("/work/shared", &format!("w{worker}-item-{i}"), &cfg);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("worker finished");
        }

        let entries = HistoryStore::open(&path).load_project("/work/shared", 200);
        assert_eq!(entries.len(), 100);
    }

    #[test]
    fn format_history_preview_flattens_newlines() {
        assert_eq!(format_history_preview("single"), "single");
        assert_eq!(
            format_history_preview("line 1\r\nline 2\nline 3"),
            "line 1 ↵ line 2 ↵ line 3"
        );
    }

    #[test]
    fn prefix_suggestion_matches_most_recent_utf8_and_multiline_entries() {
        let mut history = PromptHistory::default();
        history.push("cargo test --lib".into(), 10);
        history.push("cargo test --workspace\nsecond line".into(), 10);
        history.push("cargo test".into(), 10);
        history.push("你好世界\n下一行".into(), 10);
        history.push("ctrl\x1b[31m red".into(), 10);
        history.push("osc\x1b]0;title\x07 ok".into(), 10);

        assert_eq!(history.prefix_suggestion(""), None);
        // Exact match ("cargo test") is skipped, so the next most-recent longer entry wins and is
        // trimmed at the first newline.
        assert_eq!(
            history.prefix_suggestion("cargo test"),
            Some(" --workspace".into())
        );
        assert_eq!(history.prefix_suggestion("你好"), Some("世界".into()));
        assert_eq!(history.prefix_suggestion("ctrl"), Some(" red".into()));
        assert_eq!(history.prefix_suggestion("osc"), Some(" ok".into()));
        assert_eq!(history.prefix_suggestion("unmatched"), None);
    }

    #[test]
    fn sanitize_ghost_suffix_strips_draft_prefix_newlines_and_controls() {
        assert_eq!(sanitize_ghost_suffix("", "suffix"), None);
        assert_eq!(
            sanitize_ghost_suffix("cargo ", "cargo test --all\nmore"),
            Some("test --all".into())
        );
        assert_eq!(
            sanitize_ghost_suffix("cargo ", "test\x07 --lib\r\nignored"),
            Some("test --lib".into())
        );
        assert_eq!(
            sanitize_ghost_suffix("cargo ", "\x1b[31m test\x1b[0m\t\x1b]0;title\x07 ok"),
            Some(" test ok".into())
        );
        assert_eq!(sanitize_ghost_suffix("cargo ", "\nonly next line"), None);
        assert_eq!(sanitize_ghost_suffix("cargo ", "\x1b[31m\t"), None);
    }
}
