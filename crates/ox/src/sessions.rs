//! Session persistence helpers and `ox sessions` subcommand handlers.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use ox_core::message::Message;
use ox_core::session::{SessionStore, generate_session_id};

const MAX_TITLE_CHARS: usize = 60;
const SESSION_DB_FILENAME: &str = "sessions.db";
const SESSION_DIR_NAME: &str = "ox";

/// How `ox` interacts with the SQLite session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// Do not read or write any session state (`--no-session`).
    Ephemeral,
    /// Create a brand-new session (default).
    New,
    /// Resume a specific session by identifier (`--session <id>`).
    Resume(String),
    /// Resume the most recently updated session (`--continue`).
    Continue,
    /// Fork a specific session by identifier (`--session <id> --fork`).
    Fork(String),
    /// Fork the most recently updated session (`--fork` or `--continue --fork`).
    ForkLatest,
}

/// Active session state prepared before running the agent loop.
#[derive(Debug)]
pub(crate) struct ActiveSession {
    /// Session identifier being created or resumed.
    pub(crate) id: String,
    /// Previously stored messages loaded for this session.
    pub(crate) prior_messages: Vec<Message>,
}

/// Resolves the SQLite session database path, honoring an explicit override or XDG defaults.
pub(crate) fn resolve_session_db_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        return Ok(path);
    }

    default_session_db_path_from(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Opens the SQLite session store at `override_path` or the default XDG data location.
pub(crate) fn open_session_store(override_path: Option<PathBuf>) -> Result<SessionStore> {
    let db_path = resolve_session_db_path(override_path)?;
    SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))
}

fn default_session_db_path_from(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf> {
    let Some(dir) = ox_core::xdg::data_home_from(xdg_data_home, home) else {
        bail!("cannot determine session database path. Set --session-db, XDG_DATA_HOME, or HOME");
    };

    Ok(dir.join(SESSION_DIR_NAME).join(SESSION_DB_FILENAME))
}

/// Derives a compact single-line session title from the initial user prompt.
fn derive_session_title(prompt: &str) -> String {
    let normalized = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return "Untitled".to_owned();
    }

    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Formats a Unix epoch millisecond timestamp as UTC `YYYY-MM-DD HH:MM:SSZ`.
fn format_timestamp_millis(millis: i64) -> String {
    let secs = millis.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);

    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    // Howard Hinnant's civil-from-days algorithm for the proleptic Gregorian calendar.
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

/// Opens or creates the session selected by `mode` and prints its status to `stderr`.
pub(crate) fn prepare_session(
    store: &SessionStore,
    mode: &SessionMode,
    model: &str,
    workdir: &Path,
    prompt: &str,
    mut stderr: impl Write,
) -> Result<ActiveSession> {
    match mode {
        SessionMode::Ephemeral => {
            bail!("prepare_session called for ephemeral session mode");
        }

        SessionMode::New => {
            let id = generate_session_id();
            let title = derive_session_title(prompt);
            let working_dir = workdir.display().to_string();
            store
                .create_session(&id, &title, model, &working_dir)
                .with_context(|| format!("failed to create session {id}"))?;
            writeln!(stderr, "[session] created {id}")?;
            Ok(ActiveSession {
                id,
                prior_messages: Vec::new(),
            })
        }

        SessionMode::Resume(id) => {
            let session = store
                .get_session(id)
                .with_context(|| format!("failed to load session {id}"))?
                .with_context(|| format!("session not found: {id}"))?;
            resume_session(store, session.id, &mut stderr)
        }

        SessionMode::Continue => {
            let latest = store
                .list_sessions()
                .context("failed to list sessions")?
                .into_iter()
                .next()
                .context("no sessions found to continue")?;
            resume_session(store, latest.id, &mut stderr)
        }

        SessionMode::Fork(source_id) => fork_session(store, source_id, &mut stderr),

        SessionMode::ForkLatest => {
            let latest = store
                .list_sessions()
                .context("failed to list sessions")?
                .into_iter()
                .next()
                .context("no sessions found to fork")?;
            fork_session(store, &latest.id, &mut stderr)
        }
    }
}

fn fork_session(
    store: &SessionStore,
    source_id: &str,
    stderr: &mut dyn Write,
) -> Result<ActiveSession> {
    let new_id = store
        .fork_session(source_id, None)
        .with_context(|| format!("failed to fork session {source_id}"))?;
    let prior_messages = load_active_hydrated_messages(store, &new_id)?;
    writeln!(stderr, "[session] forked {source_id} -> {new_id}")?;
    Ok(ActiveSession {
        id: new_id,
        prior_messages,
    })
}

fn load_active_hydrated_messages(store: &SessionStore, session_id: &str) -> Result<Vec<Message>> {
    store
        .load_active_messages(session_id)
        .with_context(|| format!("failed to load active messages for session {session_id}"))?
        .into_iter()
        .map(|message| {
            store
                .hydrate_message(&message)
                .with_context(|| format!("failed to hydrate message in session {session_id}"))
        })
        .collect()
}

fn resume_session(
    store: &SessionStore,
    id: String,
    stderr: &mut dyn Write,
) -> Result<ActiveSession> {
    let prior_messages = load_active_hydrated_messages(store, &id)?;
    writeln!(stderr, "[session] resumed {id}")?;
    Ok(ActiveSession { id, prior_messages })
}

/// Appends newly produced messages (user prompt, assistant turns, and tool results) to `store`.
pub(crate) fn persist_new_messages(
    store: &SessionStore,
    session_id: &str,
    new_messages: &[Message],
) -> Result<()> {
    for message in new_messages {
        store
            .append_message(session_id, message)
            .with_context(|| format!("failed to persist message to session {session_id}"))?;
    }
    Ok(())
}

/// Lists persisted sessions ordered by `updated_at` descending.
pub(crate) fn run_sessions_list(store: &SessionStore, mut stdout: impl Write) -> Result<()> {
    let sessions = store.list_sessions().context("failed to list sessions")?;
    if sessions.is_empty() {
        writeln!(stdout, "No sessions found.")?;
        return Ok(());
    }

    writeln!(
        stdout,
        "{:<24}  {:<20}  {:<20}  TITLE",
        "ID", "MODEL", "UPDATED"
    )?;
    for session in sessions {
        let updated = format_timestamp_millis(session.updated_at);
        writeln!(
            stdout,
            "{:<24}  {:<20}  {:<20}  {}",
            session.id, session.model, updated, session.title
        )?;
    }
    Ok(())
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
        bail!("session not found: {id}");
    }

    writeln!(stdout, "Deleted session {id}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    use indoc::indoc;

    use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
    use ox_core::session::SessionStore;

    use super::{
        SessionMode, default_session_db_path_from, derive_session_title, format_timestamp_millis,
        generate_session_id, persist_new_messages, prepare_session, resolve_session_db_path,
        run_sessions_delete, run_sessions_list,
    };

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
    fn default_session_db_path_from_uses_xdg_then_home() {
        let xdg = default_session_db_path_from(
            Some(OsStr::new("/xdg/data")),
            Some(OsStr::new("/home/user")),
        )
        .expect("xdg path should resolve");
        assert_eq!(xdg, PathBuf::from("/xdg/data/ox/sessions.db"));

        let fallback =
            default_session_db_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/user")))
                .expect("home fallback should resolve");
        assert_eq!(
            fallback,
            PathBuf::from("/home/user/.local/share/ox/sessions.db")
        );

        let err = default_session_db_path_from(None, None)
            .expect_err("missing XDG_DATA_HOME and HOME must fail");
        assert!(
            err.to_string()
                .contains("cannot determine session database path")
        );
    }

    #[test]
    fn generate_session_id_produces_unique_ids() {
        let first = generate_session_id();
        let second = generate_session_id();
        assert_ne!(first, second);
        assert!(first.contains('-'));
    }

    #[test]
    fn derive_session_title_normalizes_and_truncates() {
        assert_eq!(derive_session_title("   \n\t  "), "Untitled");
        assert_eq!(
            derive_session_title("  fix   failing\n tests "),
            "fix failing tests"
        );

        let long_prompt = "a".repeat(80);
        let title = derive_session_title(&long_prompt);
        assert_eq!(title.len(), 63);
        assert!(title.ends_with("..."));
    }

    #[test]
    fn format_timestamp_millis_formats_utc() {
        assert_eq!(format_timestamp_millis(0), "1970-01-01 00:00:00Z");
        // 2026-03-15 12:34:56 UTC
        assert_eq!(
            format_timestamp_millis(1_773_578_096_500),
            "2026-03-15 12:34:56Z"
        );
    }

    #[test]
    fn prepare_session_creates_resumes_and_continues() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let workdir = Path::new("/tmp/workspace");

        let mut stderr = Vec::new();
        let created = prepare_session(
            &store,
            &SessionMode::New,
            "gemini-4-hydrogen",
            workdir,
            "explain rust ownership",
            &mut stderr,
        )
        .expect("create session");
        assert_eq!(created.prior_messages, Vec::new());
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] created {}\n", created.id)
        );

        persist_new_messages(
            &store,
            &created.id,
            &[
                Message::user("explain rust ownership"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "Ownership tracks values.".into(),
                    }],
                },
            ],
        )
        .expect("persist messages");

        let mut stderr = Vec::new();
        let resumed = prepare_session(
            &store,
            &SessionMode::Resume(created.id.clone()),
            "gemini-4-hydrogen",
            workdir,
            "follow up",
            &mut stderr,
        )
        .expect("resume session");
        assert_eq!(resumed.id, created.id);
        assert_eq!(resumed.prior_messages.len(), 2);
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] resumed {}\n", created.id)
        );

        let mut stderr = Vec::new();
        let continued = prepare_session(
            &store,
            &SessionMode::Continue,
            "gemini-4-hydrogen",
            workdir,
            "another follow up",
            &mut stderr,
        )
        .expect("continue session");
        assert_eq!(continued.id, created.id);
        assert_eq!(continued.prior_messages.len(), 2);

        let mut stderr = Vec::new();
        let err = prepare_session(
            &store,
            &SessionMode::Resume("missing-id".into()),
            "gemini-4-hydrogen",
            workdir,
            "hi",
            &mut stderr,
        )
        .expect_err("missing session must fail");
        assert!(err.to_string().contains("session not found: missing-id"));

        let mut stderr = Vec::new();
        let err = prepare_session(
            &store,
            &SessionMode::Ephemeral,
            "gemini-4-hydrogen",
            workdir,
            "hi",
            &mut stderr,
        )
        .expect_err("ephemeral mode must fail in prepare_session");
        assert!(err.to_string().contains("ephemeral"));

        let empty_store = SessionStore::open_in_memory().expect("open empty store");
        let mut stderr = Vec::new();
        let err = prepare_session(
            &empty_store,
            &SessionMode::Continue,
            "gemini-4-hydrogen",
            workdir,
            "hi",
            &mut stderr,
        )
        .expect_err("continue on empty store must fail");
        assert!(err.to_string().contains("no sessions found"));
    }

    #[test]
    fn prepare_session_forks_by_id_and_latest() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let workdir = Path::new("/tmp/workspace");

        let mut stderr = Vec::new();
        let created = prepare_session(
            &store,
            &SessionMode::New,
            "gemini-4-hydrogen",
            workdir,
            "explain rust ownership",
            &mut stderr,
        )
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

        let mut stderr = Vec::new();
        let forked = prepare_session(
            &store,
            &SessionMode::Fork(created.id.clone()),
            "gemini-4-hydrogen",
            workdir,
            "forked follow up",
            &mut stderr,
        )
        .expect("fork session by id");
        assert_ne!(forked.id, created.id);
        assert_eq!(forked.prior_messages.len(), 2);
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] forked {} -> {}\n", created.id, forked.id)
        );

        let mut stderr = Vec::new();
        let forked_latest = prepare_session(
            &store,
            &SessionMode::ForkLatest,
            "gemini-4-hydrogen",
            workdir,
            "fork latest",
            &mut stderr,
        )
        .expect("fork latest session");
        assert_ne!(forked_latest.id, created.id);
        assert_eq!(forked_latest.prior_messages.len(), 2);

        let empty_store = SessionStore::open_in_memory().expect("open empty store");
        let mut stderr = Vec::new();
        let err = prepare_session(
            &empty_store,
            &SessionMode::ForkLatest,
            "gemini-4-hydrogen",
            workdir,
            "hi",
            &mut stderr,
        )
        .expect_err("fork latest on empty store must fail");
        assert!(err.to_string().contains("no sessions found"));
    }

    #[test]
    fn run_sessions_list_and_delete_manage_sessions() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        let mut stdout = Vec::new();
        run_sessions_list(&store, &mut stdout).expect("list empty store");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "No sessions found.\n"
        );

        store
            .create_session("session-1", "First task", "claude-sonnet-5-5", "/tmp")
            .expect("create session-1");
        store
            .create_session("session-2", "Second task", "gpt-6.2", "/tmp")
            .expect("create session-2");

        let mut stdout = Vec::new();
        run_sessions_list(&store, &mut stdout).expect("list sessions");
        let output = String::from_utf8(stdout).expect("utf8");
        assert!(output.contains("ID"));
        assert!(output.contains("session-1"));
        assert!(output.contains("claude-sonnet-5-5"));
        assert!(output.contains("First task"));
        assert!(output.contains("session-2"));
        assert!(output.contains("gpt-6.2"));
        assert!(output.contains("Second task"));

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

    #[test]
    fn prepare_session_hydrates_attachments_on_resume_and_fork() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let workdir = Path::new("/tmp/workspace");

        let mut stderr = Vec::new();
        let created = prepare_session(
            &store,
            &SessionMode::New,
            "gemini-4-hydrogen",
            workdir,
            "inspect image",
            &mut stderr,
        )
        .expect("create session");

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
            &[Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "inspect image".into(),
                    },
                    attachment.clone(),
                ],
            }],
        )
        .expect("persist message with attachment");

        // Stored message on disk uses BlobRef, while resume/fork must hydrate back to Base64.
        let raw_stored = store.load_messages(&created.id).expect("load raw messages");
        assert!(matches!(
            &raw_stored[0].message.content[1],
            ContentBlock::Attachment {
                source: AttachmentSource::BlobRef { .. },
                ..
            }
        ));

        let mut stderr = Vec::new();
        let resumed = prepare_session(
            &store,
            &SessionMode::Resume(created.id.clone()),
            "gemini-4-hydrogen",
            workdir,
            "follow up",
            &mut stderr,
        )
        .expect("resume session");
        assert_eq!(resumed.prior_messages[0].content[1], attachment);

        let mut stderr = Vec::new();
        let forked = prepare_session(
            &store,
            &SessionMode::Fork(created.id),
            "gemini-4-hydrogen",
            workdir,
            "forked follow up",
            &mut stderr,
        )
        .expect("fork session");
        assert_eq!(forked.prior_messages[0].content[1], attachment);
    }

    #[test]
    fn prepare_session_resumes_from_compaction_boundary() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let workdir = Path::new("/tmp/workspace");

        let mut stderr = Vec::new();
        let created = prepare_session(
            &store,
            &SessionMode::New,
            "gemini-4-hydrogen",
            workdir,
            "initial task",
            &mut stderr,
        )
        .expect("create session");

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

        let summary = indoc! {"
            <compaction-summary>
            Compacted turn 1
            </compaction-summary>"};
        let stored = store.load_messages(&created.id).expect("load messages");
        store
            .record_compaction(&created.id, stored[1].seq, summary, "manual")
            .expect("record compaction");

        let mut stderr = Vec::new();
        let resumed = prepare_session(
            &store,
            &SessionMode::Resume(created.id.clone()),
            "gemini-4-hydrogen",
            workdir,
            "turn 3",
            &mut stderr,
        )
        .expect("resume compacted session");

        assert_eq!(
            resumed.prior_messages,
            vec![
                Message::user(summary),
                Message::user("turn 2"),
                Message::assistant("reply 2"),
            ]
        );
    }

    #[test]
    fn prepare_session_fork_respects_compaction_boundary() {
        let store = SessionStore::open_in_memory().expect("in-memory session store");
        let workdir = Path::new("/tmp/project");
        let mut stderr = Vec::new();

        let created = prepare_session(
            &store,
            &SessionMode::New,
            "gemini-4-hydrogen",
            workdir,
            "initial task",
            &mut stderr,
        )
        .expect("create session");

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

        let summary = indoc! {"
            <compaction-summary>
            Compacted turn 1
            </compaction-summary>"};
        let stored = store.load_messages(&created.id).expect("load messages");
        store
            .record_compaction(&created.id, stored[1].seq, summary, "manual")
            .expect("record compaction");

        let mut stderr = Vec::new();
        let forked = prepare_session(
            &store,
            &SessionMode::Fork(created.id.clone()),
            "gemini-4-hydrogen",
            workdir,
            "turn 3",
            &mut stderr,
        )
        .expect("fork compacted session");

        assert_ne!(forked.id, created.id);
        assert_eq!(
            forked.prior_messages,
            vec![
                Message::user(summary),
                Message::user("turn 2"),
                Message::assistant("reply 2"),
            ]
        );
    }
}
