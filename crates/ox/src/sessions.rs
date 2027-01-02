//! Session persistence helpers and `ox sessions` subcommand handlers.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use indoc::writedoc;
use jiff::Timestamp;
use jiff::tz::Offset;
use ox_core::mailbox::PeerRegistry;
use ox_core::message::{
    ContentBlock, Message, Role, format_citations_footer, format_server_tool_result,
    format_server_tool_summary,
};
use ox_core::session::{
    ForkPoint, PrunePolicy, SessionArchiveFilter, SessionError, SessionLeaseDir, SessionRecord,
    SessionStore, build_session_tree, derive_session_title, effective_archived_flags,
    generate_session_id,
};

use crate::{SessionPruneArgs, SessionShowArgs};

const SESSION_DB_FILENAME: &str = "sessions.db";
const SESSION_DIR_NAME: &str = "ox";

/// How `ox` interacts with the SQLite session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// Create a brand-new session (default).
    New,
    /// Open the interactive `/resume` session picker (`ox --resume` / `ox -r`).
    Pick,
    /// Resume a specific session by identifier (`--session <id>` or `--resume <id>`).
    Resume(String),
    /// Resume the most recently updated session (`-c` / `--continue`).
    Continue,
    /// Fork a specific session by identifier (`--session <id> --fork` or `--resume <id> --fork`).
    Fork(String),
    /// Fork the most recently updated session (`--fork` or `--continue --fork`).
    ForkLatest,
}

/// Session creation metadata shared across interactive and headless entrypoints.
pub(crate) struct SessionContext<'a> {
    pub(crate) model: &'a str,
    pub(crate) workdir: &'a Path,
    pub(crate) prompt: &'a str,
}

/// Active session state prepared before running the agent loop.
#[derive(Debug)]
pub(crate) struct ActiveSession {
    /// Session identifier being created or resumed.
    pub(crate) id: String,
    /// Human-readable session title.
    pub(crate) title: String,
    /// Previously stored messages loaded for this session.
    pub(crate) prior_messages: Vec<Message>,
    pub(crate) has_compaction_summary: bool,
    /// Cumulative estimated session cost in microdollars, or `None` when unset.
    pub(crate) cost_micros: Option<i64>,
}

/// Opens the SQLite session store at `override_path` or the default XDG data location.
pub(crate) fn open_session_store(override_path: Option<PathBuf>) -> Result<SessionStore> {
    let db_path = resolve_session_db_path(override_path)?;
    SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))
}

/// Opens a shared SQLite session store when `session_mode` enables persistence.
pub(crate) fn open_optional_session_store(
    session_mode: Option<&SessionMode>,
    session_db: Option<PathBuf>,
) -> Result<Option<Arc<Mutex<SessionStore>>>> {
    open_shared_session_store(session_mode.is_some(), session_db)
}

/// Opens a shared SQLite session store when `persist` is `true`.
pub(crate) fn open_shared_session_store(
    persist: bool,
    session_db: Option<PathBuf>,
) -> Result<Option<Arc<Mutex<SessionStore>>>> {
    persist
        .then(|| open_session_store(session_db))
        .transpose()
        .map(|store| store.map(|store| Arc::new(Mutex::new(store))))
}

/// Resolves the SQLite session database path, honoring an explicit override or XDG defaults.
pub(crate) fn resolve_session_db_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        return Ok(path);
    }

    let Some(dir) = ox_sys::xdg::data_home() else {
        bail!("cannot determine session database path. Set --session-db, XDG_DATA_HOME, or HOME");
    };

    Ok(dir.join(SESSION_DIR_NAME).join(SESSION_DB_FILENAME))
}

/// Opens or creates the session selected by `mode` and prints its status to `stderr`.
pub(crate) fn prepare_session(
    store: &SessionStore,
    mode: &SessionMode,
    ctx: &SessionContext<'_>,
    mut stderr: impl Write,
) -> Result<ActiveSession> {
    match mode {
        SessionMode::New => create_session(store, ctx, &mut stderr),
        SessionMode::Pick => {
            bail!("--resume without a session ID is only supported in interactive mode")
        }
        SessionMode::Resume(id) => {
            let session = store
                .get_session(id)
                .with_context(|| format!("failed to load session {id}"))?
                .ok_or_else(|| SessionError::NotFound { id: id.clone() })?;
            resume_session(store, session, &mut stderr)
        }
        SessionMode::Continue => {
            let session = latest_session(store, "no sessions found to continue")?;
            resume_session(store, session, &mut stderr)
        }
        SessionMode::Fork(source_id) => fork_session(store, source_id, &mut stderr),
        SessionMode::ForkLatest => {
            let session = latest_session(store, "no sessions found to fork")?;
            fork_session(store, &session.id, &mut stderr)
        }
    }
}

fn create_session(
    store: &SessionStore,
    ctx: &SessionContext<'_>,
    stderr: &mut dyn Write,
) -> Result<ActiveSession> {
    let id = generate_session_id();
    let title = derive_session_title(ctx.prompt);
    let working_dir = ctx.workdir.display().to_string();
    store
        .create_session(&id, &title, ctx.model, &working_dir)
        .with_context(|| format!("failed to create session {id}"))?;
    writeln!(stderr, "[session] created {id}")?;
    Ok(ActiveSession {
        id,
        title,
        prior_messages: Vec::new(),
        has_compaction_summary: false,
        cost_micros: None,
    })
}

fn resume_session(
    store: &SessionStore,
    session: SessionRecord,
    stderr: &mut dyn Write,
) -> Result<ActiveSession> {
    let (prior_messages, has_compaction_summary) =
        load_hydrated_active_history(store, &session.id)?;
    writeln!(stderr, "[session] resumed {}", session.id)?;
    Ok(ActiveSession {
        id: session.id,
        title: session.title,
        prior_messages,
        has_compaction_summary,
        cost_micros: session.cost_micros,
    })
}

fn latest_session(store: &SessionStore, empty_error: &str) -> Result<SessionRecord> {
    store
        .list_sessions(SessionArchiveFilter::Active)
        .context("failed to list sessions")?
        .into_iter()
        .next()
        .with_context(|| empty_error.to_owned())
}

fn fork_session(
    store: &SessionStore,
    source_id: &str,
    stderr: &mut dyn Write,
) -> Result<ActiveSession> {
    let forked = store
        .fork_session(source_id, ForkPoint::Head, None)
        .with_context(|| format!("failed to fork session {source_id}"))?;
    let (prior_messages, has_compaction_summary) = load_hydrated_active_history(store, &forked.id)?;
    writeln!(stderr, "[session] forked {source_id} -> {}", forked.id)?;
    Ok(ActiveSession {
        id: forked.id,
        title: forked.title,
        prior_messages,
        has_compaction_summary,
        cost_micros: forked.cost_micros,
    })
}

fn load_hydrated_active_history(
    store: &SessionStore,
    session_id: &str,
) -> Result<(Vec<Message>, bool)> {
    store
        .load_hydrated_active_history(session_id)
        .with_context(|| format!("failed to load active messages for session {session_id}"))
}

/// Lists persisted sessions as a parent-child tree ordered by subtree recency descending.
pub(crate) fn run_sessions_list(
    store: &SessionStore,
    filter: SessionArchiveFilter,
    mut stdout: impl Write,
) -> Result<()> {
    let sessions = store
        .list_session_summaries(filter)
        .context("failed to list sessions")?;
    if sessions.is_empty() {
        let message = match filter {
            SessionArchiveFilter::Archived => "No archived sessions found.",
            SessionArchiveFilter::Active | SessionArchiveFilter::All => "No sessions found.",
        };
        writeln!(stdout, "{message}")?;
        return Ok(());
    }

    let tree = build_session_tree(&sessions);
    let effectively_archived = effective_archived_flags(&sessions);
    let id_width = sessions
        .iter()
        .map(|session| session.id.chars().count())
        .max()
        .unwrap_or(0)
        .max("ID".len());
    let model_width = sessions
        .iter()
        .map(|session| session.model.chars().count())
        .max()
        .unwrap_or(0)
        .max("MODEL".len());
    let updated_width = 20;

    writeln!(
        stdout,
        "{:<id_width$}  {:<model_width$}  {:<updated_width$}  TITLE",
        "ID", "MODEL", "UPDATED"
    )?;
    for node in &tree {
        let session = &sessions[node.summary_index];
        let updated = format_timestamp_millis(session.updated_at);
        let prefix = session_tree_prefix(
            node.depth,
            &node.ancestor_continuations,
            node.is_last_sibling,
        );
        write!(
            stdout,
            "{:<id_width$}  {:<model_width$}  {:<updated_width$}  {prefix}{}",
            session.id, session.model, updated, session.title
        )?;
        if session.compaction_count > 0 {
            write!(stdout, " [{} compacted]", session.compaction_count)?;
        }
        if effectively_archived[node.summary_index] {
            write!(stdout, " [archived]")?;
        }
        writeln!(stdout)?;
    }
    Ok(())
}

fn session_tree_prefix(
    depth: usize,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
) -> String {
    if depth == 0 {
        return String::new();
    }
    let mut prefix = String::with_capacity(depth * 4);
    for &continues in ancestor_continuations {
        prefix.push_str(if continues { "│  " } else { "   " });
    }
    prefix.push_str(if is_last_sibling {
        "└─ "
    } else {
        "├─ "
    });
    prefix
}

/// Formats a Unix epoch millisecond timestamp as UTC `YYYY-MM-DD HH:MM:SSZ`.
fn format_timestamp_millis(millis: i64) -> String {
    let ts = Timestamp::from_millisecond(millis).unwrap_or(Timestamp::UNIX_EPOCH);
    let dt = Offset::UTC.to_datetime(ts);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// Displays messages from a persisted session in active, full, or single-epoch mode.
pub(crate) fn run_sessions_show(
    store: &SessionStore,
    args: &SessionShowArgs,
    mut stdout: impl Write,
) -> Result<()> {
    let id = &args.id;
    let session = store
        .get_session(id)
        .with_context(|| format!("failed to load session {id}"))?;
    if session.is_none() {
        return Err(SessionError::NotFound { id: id.clone() }.into());
    }

    let messages = if args.full {
        store
            .load_messages(id)
            .with_context(|| format!("failed to load messages for session {id}"))?
            .into_iter()
            .map(|stored| stored.message)
            .collect()
    } else if let Some(epoch_num) = args.epoch {
        let epochs = store
            .list_session_epochs(id)
            .with_context(|| format!("failed to list epochs for session {id}"))?;
        if epochs.is_empty() {
            bail!("session {id} has no epochs");
        }
        let Some(epoch) = epochs.iter().find(|e| e.epoch_index == epoch_num) else {
            let available = epochs.len();
            bail!("invalid epoch {epoch_num} for session {id} (available: 1..={available})");
        };
        store
            .load_epoch_messages(id, epoch.start_seq, epoch.end_seq)
            .with_context(|| {
                format!("failed to load epoch {epoch_num} messages for session {id}")
            })?
    } else {
        store
            .load_active_messages(id)
            .with_context(|| format!("failed to load active messages for session {id}"))?
    };

    let needle = args.grep.as_deref().map(str::to_lowercase);
    let mut rendered: Vec<String> = Vec::with_capacity(messages.len());
    for message in &messages {
        let text = render_message(message);
        if let Some(ref pattern) = needle
            && !text.to_lowercase().contains(pattern)
        {
            continue;
        }
        rendered.push(text);
    }

    if rendered.is_empty() {
        if args.grep.is_some() {
            writeln!(stdout, "No matching messages.")?;
        } else {
            writeln!(stdout, "No messages found.")?;
        }
        return Ok(());
    }

    writeln!(stdout, "{}", rendered.join("\n\n"))?;
    Ok(())
}

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };

    let mut out = format!("[{role}]");
    for block in message.display_content() {
        match block {
            ContentBlock::Text { text, citations } => {
                _ = write!(out, "\n{text}");
                if let Some(footer) = format_citations_footer(citations) {
                    _ = write!(out, "\n\n{footer}");
                }
            }

            ContentBlock::Reasoning { text, .. } => {
                _ = write!(out, "\n[reasoning]\n{text}");
            }

            ContentBlock::RedactedReasoning { .. } => {
                out.push_str("\n[redacted reasoning]");
            }

            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                _ = write!(out, "\n[tool_call: {name}] {arguments}");
            }

            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => {
                let status = if *is_error { "error" } else { "ok" };
                _ = write!(out, "\n[tool_result: {call_id} ({status})]\n{content}");
            }

            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            } => {
                let label = filename.as_deref().unwrap_or("unnamed");
                _ = write!(out, "\n[attachment: {label} ({media_type})]");
            }

            ContentBlock::ServerToolUse { name, input, .. } => {
                match format_server_tool_summary(input) {
                    Some(summary) => _ = write!(out, "\n[server_tool: {name}] {summary}"),
                    None => _ = write!(out, "\n[server_tool: {name}]"),
                }
            }

            ContentBlock::ServerToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                let status = if *is_error { "error" } else { "ok" };
                let rendered = format_server_tool_result(content, *is_error);
                _ = write!(
                    out,
                    "\n[server_tool_result: {tool_use_id} ({status})]\n{rendered}"
                );
            }
        }
    }
    out
}

/// Archives a persisted session by identifier, hiding it from default listings.
pub(crate) fn run_sessions_archive(
    store: &SessionStore,
    id: &str,
    mut stdout: impl Write,
) -> Result<()> {
    match store.archive_session(id) {
        Ok(()) => {
            writeln!(stdout, "Archived session {id}")?;
            Ok(())
        }
        Err(err @ SessionError::NotFound { .. }) => Err(err.into()),
        Err(err) => Err(err).with_context(|| format!("failed to archive session {id}")),
    }
}

/// Unarchives a previously archived session by identifier.
pub(crate) fn run_sessions_unarchive(
    store: &SessionStore,
    id: &str,
    mut stdout: impl Write,
) -> Result<()> {
    match store.unarchive_session(id) {
        Ok(()) => {
            writeln!(stdout, "Unarchived session {id}")?;
            Ok(())
        }
        Err(err @ SessionError::NotFound { .. }) => Err(err.into()),
        Err(err) => Err(err).with_context(|| format!("failed to unarchive session {id}")),
    }
}

/// Deletes a persisted session and its messages by identifier.
pub(crate) fn run_sessions_delete(
    store: &SessionStore,
    id: &str,
    mut stdout: impl Write,
) -> Result<()> {
    let deleted = store
        .delete_session(id)
        .with_context(|| format!("failed to delete session {id}"))?;
    if !deleted {
        return Err(SessionError::NotFound { id: id.to_owned() }.into());
    }

    writeln!(stdout, "Deleted session {id}")?;
    Ok(())
}

/// Prunes persisted sessions and orphaned attachment blobs according to `args`, automatically
/// excluding live sessions protected by advisory leases or discovered in the local peer registry.
///
/// When `args.dry_run` is `true`, the database is opened read-only and missing databases are
/// reported as empty without creating a missing database or mutating peer registry files.
pub(crate) async fn run_sessions_prune(
    session_db: Option<PathBuf>,
    args: &SessionPruneArgs,
    stdout: impl Write,
) -> Result<()> {
    let peer_registry = if args.dry_run {
        None
    } else {
        PeerRegistry::default_registry().ok()
    };
    run_sessions_prune_with_registry(session_db, args, peer_registry.as_ref(), stdout).await
}

async fn run_sessions_prune_with_registry(
    session_db: Option<PathBuf>,
    args: &SessionPruneArgs,
    peer_registry: Option<&PeerRegistry>,
    mut stdout: impl Write,
) -> Result<()> {
    let older_than_ms = parse_prune_args(args)?;
    let db_path = resolve_session_db_path(session_db)?;
    let lease_dir = SessionLeaseDir::for_db(&db_path);

    if args.dry_run {
        match std::fs::metadata(&db_path) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                writeln!(
                    stdout,
                    "Dry run: no sessions or orphaned blobs match the prune policy."
                )?;
                return Ok(());
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect session database {}", db_path.display())
                });
            }
        }

        let store = SessionStore::open_readonly(&db_path).with_context(|| {
            format!(
                "failed to open session database read-only {}",
                db_path.display()
            )
        })?;
        let excluded = lease_dir.probe_live_readonly().with_context(|| {
            format!(
                "failed to inspect live session leases for {}",
                db_path.display()
            )
        })?;
        return run_sessions_prune_with_policy(
            &store,
            &PrunePolicy {
                older_than_ms,
                keep_latest: args.keep_latest,
                archived_only: args.archived_only,
                dry_run: true,
                exclude_session_ids: excluded,
            },
            stdout,
        );
    }

    let lease_guard = lease_dir.lock_for_prune().with_context(|| {
        format!(
            "failed to verify live session leases for {}",
            db_path.display()
        )
    })?;
    let store = SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))?;
    let mut excluded = lease_guard.live_session_ids().clone();
    excluded.extend(discover_live_session_ids(peer_registry).await);

    run_sessions_prune_with_policy(
        &store,
        &PrunePolicy {
            older_than_ms,
            keep_latest: args.keep_latest,
            archived_only: args.archived_only,
            dry_run: false,
            exclude_session_ids: excluded,
        },
        stdout,
    )
}

#[cfg(test)]
fn run_sessions_prune_with_excluded(
    store: &SessionStore,
    args: &SessionPruneArgs,
    exclude_session_ids: HashSet<String>,
    stdout: impl Write,
) -> Result<()> {
    let older_than_ms = parse_prune_args(args)?;
    run_sessions_prune_with_policy(
        store,
        &PrunePolicy {
            older_than_ms,
            keep_latest: args.keep_latest,
            archived_only: args.archived_only,
            dry_run: args.dry_run,
            exclude_session_ids,
        },
        stdout,
    )
}

fn parse_prune_args(args: &SessionPruneArgs) -> Result<Option<i64>> {
    if args.older_than.is_none() && args.keep_latest.is_none() && !args.archived_only {
        bail!("specify at least one of --older-than, --keep-latest, or --archived-only");
    }

    args.older_than
        .as_deref()
        .map(parse_duration_millis)
        .transpose()
}

fn run_sessions_prune_with_policy(
    store: &SessionStore,
    policy: &PrunePolicy,
    mut stdout: impl Write,
) -> Result<()> {
    let report = store
        .prune_sessions(policy)
        .context("failed to prune sessions")?;

    let blob_size = format_byte_size(report.reclaimed_blob_bytes);
    if report.dry_run {
        if report.pruned_sessions.is_empty() && report.pruned_blobs == 0 {
            writeln!(
                stdout,
                "Dry run: no sessions or orphaned blobs match the prune policy."
            )?;
        } else {
            writeln!(
                stdout,
                "Dry run: would prune {} session(s) ({} message(s)) and {} orphaned blob(s) ({blob_size}).",
                report.pruned_sessions.len(),
                report.pruned_messages,
                report.pruned_blobs,
            )?;
            for session in &report.pruned_sessions {
                let updated = format_timestamp_millis(session.updated_at);
                let archived_tag = if session.effectively_archived {
                    " [archived]"
                } else {
                    ""
                };
                writeln!(
                    stdout,
                    "  {}  {updated}  {}{archived_tag}",
                    session.id, session.title
                )?;
            }
        }
    } else if report.pruned_sessions.is_empty() && report.pruned_blobs == 0 {
        writeln!(
            stdout,
            "No sessions or orphaned blobs matched the prune policy."
        )?;
    } else {
        writeln!(
            stdout,
            "Pruned {} session(s) ({} message(s)) and {} orphaned blob(s) ({blob_size}).",
            report.pruned_sessions.len(),
            report.pruned_messages,
            report.pruned_blobs,
        )?;
    }

    if report.skipped_excluded > 0 {
        writeln!(
            stdout,
            "Skipped {} live/excluded session(s).",
            report.skipped_excluded
        )?;
    }

    Ok(())
}

async fn discover_live_session_ids(registry: Option<&PeerRegistry>) -> HashSet<String> {
    let Some(registry) = registry else {
        return HashSet::new();
    };
    match registry.discover_live().await {
        Ok(live) => live.into_iter().map(|record| record.session_id).collect(),
        Err(err) => {
            tracing::debug!(
                error = %format_args!("{err:#}"),
                "failed to discover live sessions before pruning"
            );
            HashSet::new()
        }
    }
}

/// Runs `VACUUM` and `PRAGMA wal_checkpoint(TRUNCATE)` on `store` and prints reclaimed byte counts.
pub(crate) fn run_sessions_vacuum(store: &SessionStore, mut stdout: impl Write) -> Result<()> {
    let report = store
        .vacuum()
        .context("failed to vacuum session database")?;
    let before_total = format_byte_size(report.before_total_bytes());
    let after_total = format_byte_size(report.after_total_bytes());
    let reclaimed = format_byte_size(report.reclaimed_bytes());
    let before_db = format_byte_size(report.before_db_bytes);
    let after_db = format_byte_size(report.after_db_bytes);
    let before_wal = format_byte_size(report.before_wal_bytes);
    let after_wal = format_byte_size(report.after_wal_bytes);
    writedoc!(
        stdout,
        "
        Vacuumed session database: {before_total} -> {after_total} (reclaimed {reclaimed})
          db:  {before_db} -> {after_db}
          wal: {before_wal} -> {after_wal}
        "
    )?;
    Ok(())
}

/// Parses a human-friendly duration such as `30d`, `24h`, `90m`, `60s`, or `2w` into milliseconds.
pub(crate) fn parse_duration_millis(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    let Some((unit_index, unit_char)) = trimmed.char_indices().next_back() else {
        bail!(
            "invalid duration '{raw}': expected a non-negative integer with unit s, m, h, d, or w (for example 30d or 12h)"
        );
    };
    let digits = &trimmed[..unit_index];
    if digits.is_empty() {
        bail!(
            "invalid duration '{raw}': expected a non-negative integer with unit s, m, h, d, or w (for example 30d or 12h)"
        );
    }
    let value: u64 = digits.parse().map_err(|_| {
        anyhow!(
            "invalid duration '{raw}': expected a non-negative integer with unit s, m, h, d, or w (for example 30d or 12h)"
        )
    })?;
    let unit_ms: u64 = match unit_char.to_ascii_lowercase() {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        'w' => 604_800_000,
        _ => {
            bail!(
                "invalid duration '{raw}': unsupported unit '{unit_char}' (expected s, m, h, d, or w)"
            )
        }
    };
    let millis = value
        .checked_mul(unit_ms)
        .and_then(|ms| i64::try_from(ms).ok())
        .with_context(|| format!("duration '{raw}' exceeds maximum supported range"))?;
    Ok(millis)
}

/// Formats a byte count with a human-readable unit and exact byte value.
pub(crate) fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;

    if bytes >= GIB {
        let whole = bytes / GIB;
        let frac = ((bytes % GIB) * 100) / GIB;
        format!("{whole}.{frac:02} GiB ({bytes} B)")
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let frac = ((bytes % MIB) * 10) / MIB;
        format!("{whole}.{frac} MiB ({bytes} B)")
    } else if bytes >= KIB {
        let whole = bytes / KIB;
        let frac = ((bytes % KIB) * 10) / KIB;
        format!("{whole}.{frac} KiB ({bytes} B)")
    } else {
        format!("{bytes} B")
    }
}

/// Lists live running `ox` sessions discovered via the local peer registry.
pub(crate) async fn run_sessions_live(json: bool, stdout: impl Write) -> Result<()> {
    let registry = PeerRegistry::default_registry()
        .context("failed to resolve peer registry directory for live sessions")?;
    run_sessions_live_in(&registry, json, stdout).await
}

async fn run_sessions_live_in(
    registry: &PeerRegistry,
    json: bool,
    mut stdout: impl Write,
) -> Result<()> {
    let live = registry
        .discover_live()
        .await
        .context("failed to discover live sessions")?;
    if json {
        serde_json::to_writer_pretty(&mut stdout, &live)
            .context("failed to serialize live sessions as JSON")?;
        writeln!(stdout)?;
        return Ok(());
    }

    if live.is_empty() {
        writeln!(stdout, "No live sessions found.")?;
        return Ok(());
    }

    let peer_width = live
        .iter()
        .map(|record| record.peer_id().chars().count())
        .max()
        .unwrap_or(0)
        .max("PEER".len());
    let pid_width = live
        .iter()
        .map(|record| record.pid.to_string().len())
        .max()
        .unwrap_or(0)
        .max("PID".len());
    let repo_names: Vec<&str> = live
        .iter()
        .map(|record| record.repo_name().unwrap_or("-"))
        .collect();
    let repo_width = repo_names
        .iter()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or(0)
        .max("REPO".len());

    writeln!(
        stdout,
        "{:<peer_width$}  {:<pid_width$}  {:<repo_width$}  CWD",
        "PEER", "PID", "REPO"
    )?;
    for (record, repo) in live.iter().zip(&repo_names) {
        write!(
            stdout,
            "{:<peer_width$}  {:<pid_width$}  {:<repo_width$}  {}",
            record.peer_id(),
            record.pid,
            repo,
            record.cwd.display()
        )?;
        if let Some(title) = record.title.as_deref() {
            write!(stdout, " ({title})")?;
        }
        writeln!(stdout)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use ox_core::agent::steering_channel;
    use ox_core::mailbox::{AgentMailbox, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
    use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
    use ox_core::session::{PrunePolicy, SessionArchiveFilter, SessionStore};
    use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        ActiveSession, SessionContext, SessionMode, format_byte_size, format_timestamp_millis,
        parse_duration_millis, prepare_session, resolve_session_db_path, run_sessions_archive,
        run_sessions_delete, run_sessions_list, run_sessions_live_in,
        run_sessions_prune_with_excluded, run_sessions_prune_with_policy,
        run_sessions_prune_with_registry, run_sessions_show, run_sessions_unarchive,
        run_sessions_vacuum,
    };
    use crate::{SessionPruneArgs, SessionShowArgs};

    #[test]
    fn resolve_session_db_path_honors_override_and_env_default() {
        let override_path = PathBuf::from("/tmp/custom-sessions.db");
        let resolved = resolve_session_db_path(Some(override_path.clone()))
            .expect("override path should resolve");
        assert_eq!(resolved, override_path);

        let default_path = resolve_session_db_path(None).expect("default path should resolve");
        assert!(default_path.ends_with("ox/sessions.db"));
    }

    #[test]
    fn prepare_session_creates_resumes_and_continues() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let (created, stderr) = run_prepare(&store, &SessionMode::New, "explain rust ownership")
            .expect("create session");
        assert_eq!(created.prior_messages, Vec::new());
        assert_eq!(stderr, format!("[session] created {}\n", created.id));

        persist_new_messages(
            &store,
            &created.id,
            &[
                Message::user("explain rust ownership"),
                Message::new(
                    Role::Assistant,
                    vec![ContentBlock::Text {
                        text: "Ownership tracks values.".into(),
                        citations: Vec::new(),
                    }],
                ),
            ],
        )
        .expect("persist messages");

        let (resumed, stderr) = run_prepare(
            &store,
            &SessionMode::Resume(created.id.clone()),
            "follow up",
        )
        .expect("resume session");
        assert_eq!(resumed.id, created.id);
        assert_eq!(resumed.prior_messages.len(), 2);
        assert_eq!(stderr, format!("[session] resumed {}\n", created.id));

        let (continued, _) = run_prepare(&store, &SessionMode::Continue, "another follow up")
            .expect("continue session");
        assert_eq!(continued.id, created.id);
        assert_eq!(continued.prior_messages.len(), 2);

        let err = run_prepare(&store, &SessionMode::Resume("missing-id".into()), "hi")
            .expect_err("missing session must fail");
        assert!(err.to_string().contains("session not found: missing-id"));

        let empty_store = SessionStore::open_in_memory().expect("open empty store");
        let err = run_prepare(&empty_store, &SessionMode::Continue, "hi")
            .expect_err("continue on empty store must fail");
        assert!(err.to_string().contains("no sessions found"));

        let err = run_prepare(&empty_store, &SessionMode::Pick, "hi")
            .expect_err("pick in non-interactive prepare_session must fail");
        assert!(
            err.to_string()
                .contains("only supported in interactive mode")
        );
    }

    #[test]
    fn prepare_session_forks_by_id_and_latest() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let (created, _) = run_prepare(&store, &SessionMode::New, "explain rust ownership")
            .expect("create session");
        persist_new_messages(
            &store,
            &created.id,
            &[
                Message::user("explain rust ownership"),
                Message::assistant("Ownership tracks values."),
            ],
        )
        .expect("persist messages");

        let (forked, stderr) = run_prepare(
            &store,
            &SessionMode::Fork(created.id.clone()),
            "forked follow up",
        )
        .expect("fork session by id");
        assert_ne!(forked.id, created.id);
        assert_eq!(forked.prior_messages.len(), 2);
        assert_eq!(
            stderr,
            format!("[session] forked {} -> {}\n", created.id, forked.id)
        );

        let (forked_latest, _) = run_prepare(&store, &SessionMode::ForkLatest, "fork latest")
            .expect("fork latest session");
        assert_ne!(forked_latest.id, created.id);
        assert_eq!(forked_latest.prior_messages.len(), 2);

        let empty_store = SessionStore::open_in_memory().expect("open empty store");
        let err = run_prepare(&empty_store, &SessionMode::ForkLatest, "hi")
            .expect_err("fork latest on empty store must fail");
        assert!(err.to_string().contains("no sessions found"));
    }

    #[test]
    fn prepare_session_hydrates_attachments_on_resume_and_fork() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let (created, _) =
            run_prepare(&store, &SessionMode::New, "inspect image").expect("create session");

        let attachment = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("diagram.png".into()),
            source: AttachmentSource::Base64 {
                data: "iVBORw0KGgo=".into(),
            },
        };
        persist_new_messages(
            &store,
            &created.id,
            &[Message::new(
                Role::User,
                vec![
                    ContentBlock::Text {
                        text: "inspect image".into(),
                        citations: Vec::new(),
                    },
                    attachment.clone(),
                ],
            )],
        )
        .expect("persist message with attachment");

        // Stored message on disk uses BlobRef, while resume / fork must hydrate back to Base64.
        let raw_stored = store.load_messages(&created.id).expect("load raw messages");
        assert!(matches!(
            &raw_stored[0].message.content[1],
            ContentBlock::Attachment {
                source: AttachmentSource::BlobRef { .. },
                ..
            }
        ));

        let (resumed, _) = run_prepare(
            &store,
            &SessionMode::Resume(created.id.clone()),
            "follow up",
        )
        .expect("resume session");
        assert_eq!(resumed.prior_messages[0].content[1], attachment);

        let (forked, _) = run_prepare(&store, &SessionMode::Fork(created.id), "forked follow up")
            .expect("fork session");
        assert_eq!(forked.prior_messages[0].content[1], attachment);
    }

    #[test]
    fn prepare_session_resume_and_fork_respect_compaction_boundary() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let (created, _) =
            run_prepare(&store, &SessionMode::New, "initial task").expect("create session");

        persist_new_messages(
            &store,
            &created.id,
            &[
                Message::user("turn 1"),
                Message::assistant("reply 1"),
                Message::user("turn 2"),
                Message::assistant("reply 2"),
            ],
        )
        .expect("persist messages");

        let stored = store.load_messages(&created.id).expect("load messages");
        let compaction = store
            .record_compaction(&created.id, stored[1].seq, "Compacted turn 1", "manual")
            .expect("record compaction");

        let expected = vec![
            compaction.to_summary_message(),
            Message::user("turn 2"),
            Message::assistant("reply 2"),
        ];

        for (label, mode, expect_same_id) in [
            ("resume", SessionMode::Resume(created.id.clone()), true),
            ("fork", SessionMode::Fork(created.id.clone()), false),
        ] {
            let (prepared, _) =
                run_prepare(&store, &mode, "turn 3").expect("prepare compacted session");

            assert_eq!(prepared.id == created.id, expect_same_id, "mode `{label}`");
            assert_eq!(prepared.prior_messages, expected, "mode `{label}`");
            assert!(prepared.has_compaction_summary, "mode `{label}`");
        }
    }

    #[test]
    fn run_sessions_list_handles_empty_and_populated_store() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Active, &mut stdout)
            .expect("list empty store");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "No sessions found.\n"
        );

        let long_model = "test-model-very-long-identifier-v1";
        store
            .create_session("session-1", "First task", long_model, "/tmp")
            .expect("create session-1");
        store
            .create_session("session-2", "Second task", TEST_MODEL_ALT, "/tmp")
            .expect("create session-2");

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Active, &mut stdout)
            .expect("list sessions");
        let output = String::from_utf8(stdout).expect("utf8");
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 3);
        let title_col = lines[0].find("TITLE").expect("TITLE header column");
        assert_eq!(
            lines[1]
                .find("First task")
                .or_else(|| lines[1].find("Second task")),
            Some(title_col),
            "row 1 title should align with TITLE header:\n{output}"
        );
        assert_eq!(
            lines[2]
                .find("First task")
                .or_else(|| lines[2].find("Second task")),
            Some(title_col),
            "row 2 title should align with TITLE header:\n{output}"
        );
        assert!(output.contains("session-1"));
        assert!(output.contains(long_model));
        assert!(output.contains("session-2"));
        assert!(output.contains(TEST_MODEL_ALT));
    }

    #[test]
    fn run_sessions_list_renders_tree_connectors_and_epoch_counts() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("s-root", "Root task", TEST_MODEL, "/tmp")
            .expect("create root");
        persist_new_messages(
            &store,
            "s-root",
            &[
                Message::user("first"),
                Message::assistant("reply"),
                Message::user("second"),
            ],
        )
        .expect("persist root messages");
        store
            .record_compaction("s-root", 1, "Summary 1", "manual")
            .expect("record compaction");
        store
            .create_child_session("s-branch-a", "Branch A", TEST_MODEL, "/tmp", "s-root")
            .expect("create branch a");
        store
            .create_child_session(
                "s-branch-a1",
                "Grandchild A1",
                TEST_MODEL,
                "/tmp",
                "s-branch-a",
            )
            .expect("create grandchild");
        store
            .create_child_session("s-branch-b", "Branch B", TEST_MODEL, "/tmp", "s-root")
            .expect("create branch b");
        persist_new_messages(&store, "s-branch-a1", &[Message::user("latest")])
            .expect("bump grandchild timestamp");

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Active, &mut stdout).expect("list tree");
        let output = String::from_utf8(stdout).expect("utf8");
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 5, "expected header + 4 rows:\n{output}");

        let title_col = lines[0].find("TITLE").expect("TITLE header column");
        let titles: Vec<&str> = lines[1..].iter().map(|line| &line[title_col..]).collect();
        assert_eq!(
            titles,
            vec![
                "Root task [1 compacted]",
                "├─ Branch A",
                "│  └─ Grandchild A1",
                "└─ Branch B",
            ]
        );
    }

    #[test]
    fn run_sessions_archive_unarchive_and_list_filters() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("s-active", "Active task", TEST_MODEL, "/tmp")
            .expect("create active");
        store
            .create_session("s-old", "Old task", TEST_MODEL, "/tmp")
            .expect("create old");

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Archived, &mut stdout)
            .expect("list empty archived");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "No archived sessions found.\n"
        );

        let mut stdout = Vec::new();
        run_sessions_archive(&store, "s-old", &mut stdout).expect("archive session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Archived session s-old\n"
        );

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Active, &mut stdout).expect("list active");
        let active_out = String::from_utf8(stdout).expect("utf8");
        assert!(active_out.contains("s-active"));
        assert!(!active_out.contains("s-old"));

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Archived, &mut stdout)
            .expect("list archived");
        let archived_out = String::from_utf8(stdout).expect("utf8");
        assert!(!archived_out.contains("s-active"));
        assert!(archived_out.contains("s-old"));
        assert!(archived_out.contains("Old task [archived]"));

        let mut stdout = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::All, &mut stdout).expect("list all");
        let all_out = String::from_utf8(stdout).expect("utf8");
        assert!(all_out.contains("s-active"));
        assert!(all_out.contains("s-old"));
        assert!(all_out.contains("Old task [archived]"));

        let mut stdout = Vec::new();
        run_sessions_unarchive(&store, "s-old", &mut stdout).expect("unarchive session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Unarchived session s-old\n"
        );

        let err = run_sessions_archive(&store, "missing", Vec::new())
            .expect_err("missing session archive must fail");
        assert!(err.to_string().contains("session not found: missing"));
        let err = run_sessions_unarchive(&store, "missing", Vec::new())
            .expect_err("missing session unarchive must fail");
        assert!(err.to_string().contains("session not found: missing"));
    }

    #[test]
    fn format_timestamp_millis_formats_utc_including_leap_days() {
        let cases = [
            ("unix epoch", 0, "1970-01-01 00:00:00Z"),
            ("century leap day", 951_782_400_000, "2000-02-29 00:00:00Z"),
            ("leap day end", 1_709_251_199_000, "2024-02-29 23:59:59Z"),
            ("standard date", 1_773_578_096_500, "2026-03-15 12:34:56Z"),
        ];

        for (label, millis, expected) in cases {
            assert_eq!(format_timestamp_millis(millis), expected, "case: {label}");
        }
    }

    #[test]
    fn run_sessions_show_renders_active_full_epoch_and_grep() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-show", "Show test", TEST_MODEL, "/tmp")
            .expect("create session");
        persist_new_messages(
            &store,
            "session-show",
            &[
                Message::user("early Alpha question"),
                Message::assistant("early alpha answer"),
                Message::user("later Beta question"),
                Message::assistant("later beta answer"),
            ],
        )
        .expect("persist messages");
        store
            .record_compaction("session-show", 1, "Summary of Alpha", "manual")
            .expect("record compaction");

        let show = |full: bool, epoch: Option<usize>, grep: Option<&str>| {
            let mut stdout = Vec::new();
            run_sessions_show(
                &store,
                &SessionShowArgs {
                    id: "session-show".into(),
                    full,
                    epoch,
                    grep: grep.map(ToOwned::to_owned),
                },
                &mut stdout,
            )
            .expect("show session");
            String::from_utf8(stdout).expect("utf8")
        };

        let active = show(false, None, None);
        let full = show(true, None, None);
        let epoch_one = show(false, Some(1), None);
        let filtered = show(true, None, Some("ALPHA QUESTION"));
        let combined = format!(
            "=== active ===\n{active}=== full ===\n{full}=== epoch 1 ===\n{epoch_one}=== grep ===\n{filtered}"
        );
        insta::assert_snapshot!(combined, @"
        === active ===
        [user]
        <compaction-summary>
        Summary of Alpha
        </compaction-summary>

        [user]
        later Beta question

        [assistant]
        later beta answer
        === full ===
        [user]
        early Alpha question

        [assistant]
        early alpha answer

        [user]
        later Beta question

        [assistant]
        later beta answer
        === epoch 1 ===
        [user]
        early Alpha question

        [assistant]
        early alpha answer
        === grep ===
        [user]
        early Alpha question
        ");
    }

    #[test]
    fn run_sessions_show_handles_empty_session_and_unmatched_grep() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-empty", "Empty test", TEST_MODEL, "/tmp")
            .expect("create empty session");

        let mut stdout = Vec::new();
        run_sessions_show(
            &store,
            &SessionShowArgs {
                id: "session-empty".into(),
                full: false,
                epoch: None,
                grep: None,
            },
            &mut stdout,
        )
        .expect("show empty session");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "No messages found.\n"
        );

        persist_new_messages(&store, "session-empty", &[Message::user("hello world")])
            .expect("persist message");

        let mut stdout = Vec::new();
        run_sessions_show(
            &store,
            &SessionShowArgs {
                id: "session-empty".into(),
                full: false,
                epoch: None,
                grep: Some("nomatch".into()),
            },
            &mut stdout,
        )
        .expect("show unmatched grep");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "No matching messages.\n"
        );
    }

    #[test]
    fn run_sessions_show_renders_all_content_block_variants() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-blocks", "Blocks test", TEST_MODEL, "/tmp")
            .expect("create session");
        persist_new_messages(
            &store,
            "session-blocks",
            &[
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::Text {
                            text: "inspect files".into(),
                            citations: Vec::new(),
                        },
                        ContentBlock::Attachment {
                            media_type: "image/png".into(),
                            filename: Some("diagram.png".into()),
                            source: AttachmentSource::Base64 {
                                data: "iVBORw0KGgo=".into(),
                            },
                        },
                        ContentBlock::Attachment {
                            media_type: "application/pdf".into(),
                            filename: None,
                            source: AttachmentSource::Base64 {
                                data: "AAAA".into(),
                            },
                        },
                    ],
                ),
                Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Reasoning {
                            text: "check the diagram first".into(),
                            signature: Some("sig-1".into()),
                            wire: None,
                        },
                        ContentBlock::RedactedReasoning {
                            data: "opaque".into(),
                            wire: None,
                        },
                        ContentBlock::ToolCall {
                            id: "call-1".into(),
                            name: "read".into(),
                            arguments: json!({ "path": "src/main.rs" }),
                            thought_signature: None,
                            wire: None,
                        },
                    ],
                ),
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::ToolResult {
                            call_id: "call-1".into(),
                            content: "fn main() {}".into(),
                            is_error: false,
                        },
                        ContentBlock::ToolResult {
                            call_id: "call-2".into(),
                            content: "permission denied".into(),
                            is_error: true,
                        },
                    ],
                ),
            ],
        )
        .expect("persist messages");

        let mut stdout = Vec::new();
        run_sessions_show(
            &store,
            &SessionShowArgs {
                id: "session-blocks".into(),
                full: true,
                epoch: None,
                grep: None,
            },
            &mut stdout,
        )
        .expect("show session");
        let rendered = String::from_utf8(stdout).expect("utf8");

        insta::assert_snapshot!(rendered, @r#"
        [user]
        inspect files
        [attachment: diagram.png (image/png)]
        [attachment: unnamed (application/pdf)]

        [assistant]
        [reasoning]
        check the diagram first
        [redacted reasoning]
        [tool_call: read] {"path":"src/main.rs"}

        [user]
        [tool_result: call-1 (ok)]
        fn main() {}
        [tool_result: call-2 (error)]
        permission denied
        "#);
    }

    #[test]
    fn run_sessions_show_rejects_invalid_epoch_no_epochs_and_missing_session() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-show", "Show test", TEST_MODEL, "/tmp")
            .expect("create session");
        store
            .create_session("session-empty", "Empty test", TEST_MODEL, "/tmp")
            .expect("create empty session");
        persist_new_messages(
            &store,
            "session-show",
            &[Message::user("u0"), Message::user("u1")],
        )
        .expect("persist messages");
        store
            .record_compaction("session-show", 0, "S", "manual")
            .expect("record compaction");

        let cases = [
            (
                "epoch out of bounds",
                "session-show",
                Some(3),
                "invalid epoch 3 for session session-show (available: 1..=2)",
            ),
            ("epoch zero", "session-show", Some(0), "invalid epoch 0"),
            (
                "session without epochs",
                "session-empty",
                Some(1),
                "has no epochs",
            ),
            (
                "missing session",
                "missing",
                None,
                "session not found: missing",
            ),
        ];

        for (label, id, epoch, expected_err) in cases {
            let mut stdout = Vec::new();
            let err = run_sessions_show(
                &store,
                &SessionShowArgs {
                    id: id.into(),
                    full: false,
                    epoch,
                    grep: None,
                },
                &mut stdout,
            )
            .expect_err("invalid show call must fail");
            assert!(
                err.to_string().contains(expected_err),
                "case `{label}`: expected `{expected_err}`, got `{err:#}`"
            );
        }
    }

    #[test]
    fn run_sessions_delete_removes_existing_and_rejects_missing() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "First task", TEST_MODEL, "/tmp")
            .expect("create session-1");

        let mut stdout = Vec::new();
        run_sessions_delete(&store, "session-1", &mut stdout).expect("delete session-1");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Deleted session session-1\n"
        );
        assert!(
            store
                .get_session("session-1")
                .expect("get session-1")
                .is_none()
        );

        let mut stdout = Vec::new();
        let err = run_sessions_delete(&store, "session-1", &mut stdout)
            .expect_err("deleting missing session must fail");
        assert!(err.to_string().contains("session not found: session-1"));
    }

    #[tokio::test]
    async fn run_sessions_live_formats_empty_table_and_json_output() {
        let dir = TempDir::new().expect("tempdir");
        let registry = PeerRegistry::new(dir.path().join("peers"));

        let mut empty_out = Vec::new();
        run_sessions_live_in(&registry, false, &mut empty_out)
            .await
            .expect("empty live sessions");
        assert_eq!(
            String::from_utf8(empty_out).expect("utf8"),
            "No live sessions found.\n"
        );

        let mailbox = Arc::new(AgentMailbox::new());
        let (tx, _rx) = steering_channel();
        _ = mailbox.register(ROOT_PEER_ID, tx);
        let handle = PeerSessionHandle::start(
            registry.clone(),
            mailbox,
            ROOT_PEER_ID,
            "live-1",
            dir.path().to_path_buf(),
            Some("Demo".to_owned()),
        )
        .expect("start live peer handle");

        let mut table_out = Vec::new();
        run_sessions_live_in(&registry, false, &mut table_out)
            .await
            .expect("table live sessions");
        let table = String::from_utf8(table_out).expect("utf8");
        assert!(table.contains("PEER"));
        assert!(table.contains("session:live-1"));
        assert!(table.contains("(Demo)"));

        let mut json_out = Vec::new();
        run_sessions_live_in(&registry, true, &mut json_out)
            .await
            .expect("json live sessions");
        let parsed: Value = serde_json::from_slice(&json_out).expect("valid JSON array");
        assert_eq!(parsed.as_array().map(Vec::len), Some(1));
        assert_eq!(parsed[0]["session_id"], "live-1");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn run_sessions_live_aligns_non_ascii_repo_column_by_char_width() {
        let dir = TempDir::new().expect("tempdir");
        let registry = PeerRegistry::new(dir.path().join("peers"));
        let repo_dir = dir.path().join("café");
        std::fs::create_dir_all(&repo_dir).expect("create non-ascii repo dir");

        let mailbox = Arc::new(AgentMailbox::new());
        let (tx, _rx) = steering_channel();
        _ = mailbox.register(ROOT_PEER_ID, tx);
        let handle = PeerSessionHandle::start(
            registry.clone(),
            mailbox,
            ROOT_PEER_ID,
            "live-utf8",
            repo_dir.clone(),
            None,
        )
        .expect("start live peer handle");

        let mut table_out = Vec::new();
        run_sessions_live_in(&registry, false, &mut table_out)
            .await
            .expect("table live sessions");

        let table = String::from_utf8(table_out).expect("utf8");
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2);

        // "café" is 4 chars (5 bytes), matching "REPO" (4 chars), so CWD aligns
        // at the same character column.
        let header_cwd_col = lines[0]
            .split_once("CWD")
            .expect("header has CWD")
            .0
            .chars()
            .count();
        let row_cwd_col = lines[1]
            .split_once(&repo_dir.display().to_string())
            .expect("row has cwd")
            .0
            .chars()
            .count();
        assert_eq!(
            header_cwd_col, row_cwd_col,
            "non-ASCII repo name must align CWD column with header:\n{table}"
        );
        assert!(
            lines[0].contains("REPO  CWD"),
            "4-char repo name should not inflate REPO column width:\n{table}"
        );

        handle.shutdown().await;
    }

    #[test]
    fn parse_duration_millis_parses_supported_units_and_rejects_invalid_inputs() {
        assert_eq!(parse_duration_millis("30s").expect("30s"), 30_000);
        assert_eq!(parse_duration_millis("5m").expect("5m"), 300_000);
        assert_eq!(parse_duration_millis("2H").expect("2H"), 7_200_000);
        assert_eq!(parse_duration_millis("7d").expect("7d"), 604_800_000);
        assert_eq!(parse_duration_millis("2w").expect("2w"), 1_209_600_000);
        assert_eq!(parse_duration_millis("0s").expect("0s"), 0);

        for invalid in [
            "",
            "30",
            "d",
            "-5d",
            "10x",
            "abc",
            "30天",
            "é",
            "99999999999999w",
        ] {
            assert!(
                parse_duration_millis(invalid).is_err(),
                "expected '{invalid}' to fail"
            );
        }
    }

    #[test]
    fn run_sessions_prune_and_vacuum_format_reports_and_respect_exclusions() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open store");
        store
            .create_session("s-live", "Live", TEST_MODEL, "/work")
            .expect("create s-live");
        store
            .create_session("s-prune", "Prune me", TEST_MODEL, "/work")
            .expect("create s-prune");
        store.archive_session("s-live").expect("archive s-live");
        store.archive_session("s-prune").expect("archive s-prune");

        let mut out = Vec::new();
        let err = run_sessions_prune_with_excluded(
            &store,
            &SessionPruneArgs::default(),
            std::collections::HashSet::new(),
            &mut out,
        )
        .expect_err("empty prune args must fail");
        assert!(err.to_string().contains("--older-than"));

        let excluded = std::collections::HashSet::from(["s-live".to_owned()]);
        let mut out = Vec::new();
        run_sessions_prune_with_excluded(
            &store,
            &SessionPruneArgs {
                archived_only: true,
                dry_run: true,
                ..Default::default()
            },
            excluded.clone(),
            &mut out,
        )
        .expect("dry run");
        let dry_text = String::from_utf8(out).expect("utf8");
        assert!(dry_text.contains("Dry run: would prune 1 session(s)"));
        assert!(dry_text.contains("s-prune"));
        assert!(dry_text.contains("Skipped 1 live/excluded session(s)."));

        let mut out = Vec::new();
        run_sessions_prune_with_excluded(
            &store,
            &SessionPruneArgs {
                archived_only: true,
                ..Default::default()
            },
            excluded,
            &mut out,
        )
        .expect("real prune");
        let prune_text = String::from_utf8(out).expect("utf8");
        assert!(prune_text.contains("Pruned 1 session(s)"));
        assert!(store.get_session("s-prune").expect("get").is_none());
        assert!(store.get_session("s-live").expect("get").is_some());

        let mut out = Vec::new();
        run_sessions_vacuum(&store, &mut out).expect("vacuum");
        let vacuum_text = String::from_utf8(out).expect("utf8");
        assert!(vacuum_text.ends_with('\n'), "text={vacuum_text:?}");
        let lines: Vec<&str> = vacuum_text.lines().collect();
        assert_eq!(lines.len(), 3, "text={vacuum_text:?}");
        assert!(
            lines[0].starts_with("Vacuumed session database: ")
                && lines[0].contains(" -> ")
                && lines[0].contains("(reclaimed "),
            "line0={:?}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("  db:  ") && lines[1].contains(" -> "),
            "line1={:?}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("  wal: ") && lines[2].contains(" -> "),
            "line2={:?}",
            lines[2]
        );
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2.0 KiB (2048 B)");
    }

    #[tokio::test]
    async fn run_sessions_prune_respects_live_leases_and_cleans_stale_locks() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open store");
        store
            .create_session("s-live", "Live leased", TEST_MODEL, "/work")
            .expect("create s-live");
        store
            .create_session("s-stale", "Crashed stale", TEST_MODEL, "/work")
            .expect("create s-stale");
        store.archive_session("s-live").expect("archive s-live");
        store.archive_session("s-stale").expect("archive s-stale");

        let lease = store
            .acquire_lease("s-live")
            .expect("acquire lease")
            .expect("file-backed store returns lease");

        let lease_dir = ox_core::session::SessionLeaseDir::for_db(&db_path);
        let stale_lock = lease_dir.dir().join("s-stale.lock");
        std::fs::write(&stale_lock, b"").expect("write stale lock");

        let mut out = Vec::new();
        run_sessions_prune_with_registry(
            Some(db_path.clone()),
            &SessionPruneArgs {
                archived_only: true,
                ..Default::default()
            },
            None,
            &mut out,
        )
        .await
        .expect("prune while leased");
        let first_out = String::from_utf8(out).expect("utf8");
        assert!(first_out.contains("Pruned 1 session(s)"));
        assert!(first_out.contains("Skipped 1 live/excluded session(s)."));
        assert!(store.get_session("s-live").expect("get s-live").is_some());
        assert!(store.get_session("s-stale").expect("get s-stale").is_none());
        assert!(
            !stale_lock.exists(),
            "stale lock file should be removed during prune"
        );

        drop(lease);
        let mut out = Vec::new();
        run_sessions_prune_with_registry(
            Some(db_path.clone()),
            &SessionPruneArgs {
                archived_only: true,
                ..Default::default()
            },
            None,
            &mut out,
        )
        .await
        .expect("prune after lease drop");
        let second_out = String::from_utf8(out).expect("utf8");
        assert!(second_out.contains("Pruned 1 session(s)"));
        assert!(store.get_session("s-live").expect("get s-live").is_none());
    }

    #[tokio::test]
    async fn run_sessions_prune_dry_run_does_not_create_or_mutate_db() {
        let dir = TempDir::new().expect("tempdir");
        let missing_db = dir.path().join("missing/sessions.db");
        let missing_lease_dir = ox_core::session::SessionLeaseDir::for_db(&missing_db);

        let mut out = Vec::new();
        run_sessions_prune_with_registry(
            Some(missing_db.clone()),
            &SessionPruneArgs {
                archived_only: true,
                dry_run: true,
                ..Default::default()
            },
            None,
            &mut out,
        )
        .await
        .expect("dry-run on missing db");
        let missing_out = String::from_utf8(out).expect("utf8");
        assert!(missing_out.contains("Dry run: no sessions or orphaned blobs match"));
        assert!(
            !missing_db.exists(),
            "dry-run must not create missing database"
        );
        assert!(
            !missing_lease_dir.dir().exists(),
            "dry-run must not create lease directory"
        );

        let existing_db = dir.path().join("existing.db");
        {
            let store = SessionStore::open(&existing_db).expect("create existing db");
            store
                .create_session("s-old", "Old", TEST_MODEL, "/work")
                .expect("create s-old");
            store.archive_session("s-old").expect("archive s-old");
            store.vacuum().expect("checkpoint wal");
        }
        let before_bytes = std::fs::read(&existing_db).expect("read db before dry-run");
        let existing_lease_dir = ox_core::session::SessionLeaseDir::for_db(&existing_db);

        let mut out = Vec::new();
        run_sessions_prune_with_registry(
            Some(existing_db.clone()),
            &SessionPruneArgs {
                archived_only: true,
                dry_run: true,
                ..Default::default()
            },
            None,
            &mut out,
        )
        .await
        .expect("dry-run on existing db");
        let existing_out = String::from_utf8(out).expect("utf8");
        assert!(existing_out.contains("Dry run: would prune 1 session(s)"));
        assert!(existing_out.contains("s-old"));
        assert_eq!(
            std::fs::read(&existing_db).expect("read db after dry-run"),
            before_bytes,
            "dry-run must not modify existing database bytes"
        );
        assert!(
            !existing_lease_dir.dir().exists(),
            "dry-run must not create lease directory for existing db"
        );
    }

    #[test]
    fn sessions_list_and_prune_dry_run_tag_inherited_archived_children() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("s-parent", "Parent", TEST_MODEL, "/work")
            .expect("create parent");
        store
            .create_child_session("s-child", "Child", TEST_MODEL, "/work", "s-parent")
            .expect("create child");
        store
            .create_session("s-active", "Active", TEST_MODEL, "/work")
            .expect("create active");
        store.archive_session("s-parent").expect("archive parent");
        store.set_updated_at("s-parent", 1_000).unwrap();
        store.set_updated_at("s-child", 2_000).unwrap();
        store.set_updated_at("s-active", 3_000).unwrap();

        let mut archived_list = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::Archived, &mut archived_list)
            .expect("list archived");
        let archived_list = String::from_utf8(archived_list).expect("utf8");
        assert!(
            archived_list.contains("Child [archived]"),
            "{archived_list}"
        );
        assert!(!archived_list.contains("s-active"), "{archived_list}");

        let mut all_list = Vec::new();
        run_sessions_list(&store, SessionArchiveFilter::All, &mut all_list).expect("list all");
        let all_list = String::from_utf8(all_list).expect("utf8");
        assert!(all_list.contains("Child [archived]"), "{all_list}");
        assert!(!all_list.contains("Active [archived]"), "{all_list}");

        let mut prune_archived = Vec::new();
        run_sessions_prune_with_policy(
            &store,
            &PrunePolicy {
                archived_only: true,
                dry_run: true,
                ..PrunePolicy::default()
            },
            &mut prune_archived,
        )
        .expect("dry-run archived prune");
        let prune_archived = String::from_utf8(prune_archived).expect("utf8");
        assert!(
            prune_archived.contains("Child [archived]"),
            "{prune_archived}"
        );

        let mut prune_all = Vec::new();
        run_sessions_prune_with_policy(
            &store,
            &PrunePolicy {
                older_than_ms: Some(1_000),
                archived_only: false,
                dry_run: true,
                ..PrunePolicy::default()
            },
            &mut prune_all,
        )
        .expect("dry-run older-than prune");
        let prune_all = String::from_utf8(prune_all).expect("utf8");
        assert!(prune_all.contains("Child [archived]"), "{prune_all}");
        assert!(!prune_all.contains("Active [archived]"), "{prune_all}");
    }

    fn run_prepare(
        store: &SessionStore,
        mode: &SessionMode,
        prompt: &str,
    ) -> anyhow::Result<(ActiveSession, String)> {
        let mut stderr = Vec::new();
        let ctx = SessionContext {
            model: TEST_MODEL,
            workdir: Path::new("/tmp/workspace"),
            prompt,
        };
        let session = prepare_session(store, mode, &ctx, &mut stderr)?;
        let stderr = String::from_utf8(stderr).expect("utf8");
        Ok((session, stderr))
    }

    fn persist_new_messages(
        store: &SessionStore,
        session_id: &str,
        new_messages: &[Message],
    ) -> anyhow::Result<()> {
        for message in new_messages {
            store.append_message(session_id, message)?;
        }
        Ok(())
    }
}
