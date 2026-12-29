use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_core::agent::Agent;
use ox_core::message::{ContentBlock, Message};
use ox_core::session::{
    ConflictPolicy, DEFAULT_SESSION_TITLE, FileRestoreOutcome, FileRestorePlan, FileRestoreReport,
    ForkPoint, RewindTarget, SessionError, SessionRecord, SessionStore,
    derive_session_title_from_message, generate_session_id, is_user_turn,
    with_session_store as with_session_store_async,
};
use ox_sys::sync::lock_unpoisoned;
use ratatui::backend::Backend;

use super::compact::{cancel_active_recap, spawn_recap};
use crate::app::{
    App, BUSY_COMMAND_NOTICE_KEY, RewindMode, SESSION_ARCHIVE_NOTICE_KEY, with_session_store,
};
use crate::notices::NoticeSeverity;
use crate::runner::events::request_today_cost_refresh;
use crate::runner::recap::is_session_older_than;
use crate::runner::{LoopContext, RunnerHost, TurnPersistence};

const SESSION_CLEAR_NOTICE_KEY: &str = "session.clear";
const SESSION_FORK_NOTICE_KEY: &str = "session.fork";
const SESSION_RESUME_NOTICE_KEY: &str = "session.resume";
const SESSION_REWIND_NOTICE_KEY: &str = "session.rewind";

const MAX_SUMMARY_DETAIL_PATHS: usize = 4;

pub(super) async fn handle_rewind_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    turn_index: usize,
    prefill: bool,
) {
    if ctx.app.active_session().is_read_only() {
        ctx.app.push_notice(
            SESSION_REWIND_NOTICE_KEY,
            NoticeSeverity::Warn,
            "Read-only observer mode: cannot rewind session.",
        );
        return;
    }
    if !guard_no_active_turn(ctx, "rewind") {
        return;
    }

    let plan = match plan_rewind_files(ctx, turn_index).await {
        Ok(plan) => plan,
        Err(err) => {
            ctx.app.push_notice(
                SESSION_REWIND_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to rewind session: {err}"),
            );
            return;
        }
    };

    if plan.is_empty() {
        let bash_count = plan.bash_commands.len();
        handle_execute_rewind_action(
            ctx,
            turn_index,
            prefill,
            RewindMode::ChatOnly,
            ConflictPolicy::SkipConflicting,
        )
        .await;
        if bash_count > 0 {
            let phrase = crate::pluralize(bash_count, "bash command was", "bash commands were");
            ctx.app.push_system_message(format!(
                "Note: {bash_count} {phrase} in the rewound turns and not undone."
            ));
        }
    } else {
        ctx.app.open_rewind_mode_overlay(turn_index, prefill, plan);
    }
}

pub(super) async fn handle_execute_rewind_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    turn_index: usize,
    prefill: bool,
    mode: RewindMode,
    conflict_policy: ConflictPolicy,
) {
    if ctx.app.active_session().is_read_only() {
        ctx.app.push_notice(
            SESSION_REWIND_NOTICE_KEY,
            NoticeSeverity::Warn,
            "Read-only observer mode: cannot rewind session.",
        );
        return;
    }
    if !guard_no_active_turn(ctx, "rewind") {
        return;
    }

    let restore_report = if mode == RewindMode::ChatOnly {
        None
    } else {
        match execute_rewind_file_restore(ctx, turn_index, conflict_policy).await {
            Ok(report) => Some(report),
            Err(err) => {
                ctx.app.push_notice(
                    SESSION_REWIND_NOTICE_KEY,
                    NoticeSeverity::Error,
                    format!("Failed to restore files: {err}"),
                );
                return;
            }
        }
    };

    if mode != RewindMode::FilesOnly {
        let needs_store_rewind = rewind_needs_store_update(ctx, turn_index).await;
        if needs_store_rewind {
            if let Err(err) = ctx.host.on_rewind(turn_index).await {
                ctx.app.push_notice(
                    SESSION_REWIND_NOTICE_KEY,
                    NoticeSeverity::Error,
                    format!("Failed to rewind session: {err}"),
                );
                return;
            }
        } else if !ctx.host.is_daemon_mode()
            && let (Some(store), Some(session_id)) = (
                ctx.app.session_store().cloned(),
                ctx.app.session_id().map(str::to_owned),
            )
        {
            _ = with_session_store_async(&store, move |s| {
                s.discard_unlinked_file_snapshots(&session_id)
            })
            .await;
        }
        ctx.on_session_transition();
        if ctx.app.apply_rewind(turn_index, prefill).is_some() {
            ctx.host.reset_context_fill();
        }
        ctx.state
            .turn_persistence
            .clamp_to(ctx.app.messages().len());
    }

    if let Some(report) = restore_report
        && let Some(summary) = format_file_restore_summary(&report, ctx.app.cwd().map(Path::new))
    {
        ctx.app.push_system_message(summary);
    }
}

async fn plan_rewind_files<B: Backend, H: RunnerHost<B>>(
    ctx: &LoopContext<'_, B, H>,
    turn_index: usize,
) -> std::result::Result<FileRestorePlan, String> {
    if ctx.host.is_daemon_mode() {
        return Ok(FileRestorePlan::default());
    }
    let (Some(store), Some(session_id)) = (
        ctx.app.session_store().cloned(),
        ctx.app.session_id().map(str::to_owned),
    ) else {
        return Ok(FileRestorePlan::default());
    };
    let needs_store_rewind = rewind_needs_store_update(ctx, turn_index).await;
    with_session_store_async(&store, move |s| {
        plan_for_store(s, &session_id, turn_index, needs_store_rewind)
    })
    .await
    .map_err(|err| err.to_string())
}

async fn execute_rewind_file_restore<B: Backend, H: RunnerHost<B>>(
    ctx: &LoopContext<'_, B, H>,
    turn_index: usize,
    conflict_policy: ConflictPolicy,
) -> std::result::Result<FileRestoreReport, String> {
    if ctx.host.is_daemon_mode() {
        return Ok(FileRestoreReport::default());
    }
    let (Some(store), Some(session_id)) = (
        ctx.app.session_store().cloned(),
        ctx.app.session_id().map(str::to_owned),
    ) else {
        return Ok(FileRestoreReport::default());
    };
    let needs_store_rewind = rewind_needs_store_update(ctx, turn_index).await;
    with_session_store_async(&store, move |s| {
        let plan = plan_for_store(s, &session_id, turn_index, needs_store_rewind)?;
        s.execute_file_restore(&plan, conflict_policy)
    })
    .await
    .map_err(|err| err.to_string())
}

fn plan_for_store(
    store: &SessionStore,
    session_id: &str,
    turn_index: usize,
    needs_store_rewind: bool,
) -> std::result::Result<FileRestorePlan, SessionError> {
    if needs_store_rewind {
        store.plan_file_restore(session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
    } else {
        store.plan_file_restore_for_unpersisted_turn(session_id)
    }
}

async fn rewind_needs_store_update<B: Backend, H: RunnerHost<B>>(
    ctx: &LoopContext<'_, B, H>,
    turn_index: usize,
) -> bool {
    match (
        ctx.app.rewind_turn_message_index(turn_index),
        effective_persisted_prefix_len(ctx.app, ctx.state.turn_persistence).await,
    ) {
        (Some(msg_idx), Some(persisted_len)) => msg_idx < persisted_len,
        _ => true,
    }
}

pub(in crate::runner) fn format_file_restore_summary(
    report: &FileRestoreReport,
    cwd: Option<&Path>,
) -> Option<String> {
    let mut parts = Vec::new();
    let restored = report.restored_count();
    if restored > 0 {
        let word = crate::pluralize(restored, "file", "files");
        parts.push(format!("restored {restored} {word}"));
    }
    let deleted = report.deleted_count();
    if deleted > 0 {
        let word = crate::pluralize(deleted, "created file", "created files");
        parts.push(format!("deleted {deleted} {word}"));
    }
    let skipped_conflict = report.skipped_conflict_count();
    if skipped_conflict > 0 {
        let word = crate::pluralize(skipped_conflict, "conflicting file", "conflicting files");
        parts.push(format!("skipped {skipped_conflict} {word}"));
    }
    let skipped_oversized = report.skipped_oversized_count();
    if skipped_oversized > 0 {
        let word = crate::pluralize(skipped_oversized, "oversized file", "oversized files");
        parts.push(format!("skipped {skipped_oversized} {word}"));
    }
    let failed = report.failed_count();
    if failed > 0 {
        let word = crate::pluralize(failed, "file", "files");
        parts.push(format!("failed on {failed} {word}"));
    }
    if parts.is_empty() && report.bash_commands.is_empty() {
        return None;
    }

    let mut summary = if parts.is_empty() {
        "File restore: no file changes applied.".to_owned()
    } else {
        format!("File restore: {}.", parts.join(", "))
    };

    let detail_items: Vec<String> = report
        .entries
        .iter()
        .filter_map(|entry| {
            let rel = relative_display(&entry.path, cwd);
            match &entry.outcome {
                FileRestoreOutcome::SkippedConflict(_) => Some(format!("{rel} (conflict)")),
                FileRestoreOutcome::SkippedOversized => Some(format!("{rel} (oversized)")),
                FileRestoreOutcome::Failed(err) => Some(format!("{rel} (failed: {err})")),
                FileRestoreOutcome::Restored | FileRestoreOutcome::Deleted => None,
            }
        })
        .collect();
    if !detail_items.is_empty() {
        let shown: Vec<&str> = detail_items
            .iter()
            .take(MAX_SUMMARY_DETAIL_PATHS)
            .map(String::as_str)
            .collect();
        let overflow = detail_items.len().saturating_sub(MAX_SUMMARY_DETAIL_PATHS);
        _ = write!(summary, " [{}]", shown.join(", "));
        if overflow > 0 {
            _ = write!(summary, " (+{overflow} more)");
        }
    }

    if !report.bash_commands.is_empty() {
        let count = report.bash_commands.len();
        let phrase = crate::pluralize(count, "bash command was", "bash commands were");
        _ = write!(summary, " Note: {count} {phrase} not undone.");
    }
    Some(summary)
}

fn relative_display(path: &Path, cwd: Option<&Path>) -> String {
    if let Some(root) = cwd
        && let Ok(rel) = path.strip_prefix(root)
    {
        return rel.display().to_string();
    }
    path.display().to_string()
}

pub(in crate::runner) async fn rewind_agent_session_async(
    agent: &mut Agent,
    turn_index: usize,
) -> Result<(), String> {
    if let Some((store, session_id)) = agent.session() {
        let store = Arc::clone(store);
        let session_id = session_id.to_owned();
        with_session_store_async(&store, move |s| {
            s.rewind(&session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
                .map(|_| ())
        })
        .await
        .map_err(|err| err.to_string())?;
    }
    agent.reset_context_fill();
    Ok(())
}

#[cfg(test)]
pub(in crate::runner) fn rewind_agent_session(
    agent: &mut Agent,
    turn_index: usize,
) -> Result<(), String> {
    if let Some((store, session_id)) = agent.session() {
        with_session_store(store, |s| {
            s.rewind(session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
                .map(|_| ())
        })?;
    }
    agent.reset_context_fill();
    Ok(())
}

pub(super) fn handle_clear_action<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    if !guard_no_active_turn(ctx, "clear transcript") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_CLEAR_NOTICE_KEY, "clearing") {
        return;
    }
    ctx.on_session_transition();
    if ctx.app.session_store().is_some() {
        reset_to_fresh_persisted_session(ctx);
        let prefix = ctx.app.command_prefix();
        ctx.app.push_notice(
            SESSION_CLEAR_NOTICE_KEY,
            NoticeSeverity::Info,
            format!("Started a new session. Use {prefix}resume to reopen the previous session."),
        );
    } else {
        ctx.app.clear_permission_cache();
        ctx.state.turn_persistence.reset(0);
        ctx.app.clear_transcript();
        ctx.host.reset_session_state();
    }
    ctx.host.sync_context_metadata(ctx.app);
}

pub(super) async fn handle_fork_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    turn_index: Option<usize>,
    prefill: Option<Vec<ContentBlock>>,
) {
    if !guard_no_active_turn(ctx, "fork session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_FORK_NOTICE_KEY, "forking") {
        return;
    }
    if let Some(len) = fork_and_switch_session(
        ctx.app,
        None,
        turn_index.map_or(ForkPoint::Head, ForkPoint::ActiveUserTurn),
        None,
        turn_index.is_some(),
        ctx.host,
    )
    .await
    {
        ctx.on_session_transition();
        ctx.state.turn_persistence.reset(len);
        if let Some(blocks) = prefill {
            ctx.app.load_composer_blocks(blocks);
        }
    }
}

pub(super) fn handle_archive_session_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) {
    if !guard_no_active_turn(ctx, "archive session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_ARCHIVE_NOTICE_KEY, "archiving") {
        return;
    }
    let (Some(store), Some(session_id)) = (
        ctx.app.session_store().cloned(),
        ctx.app.session_id().map(str::to_owned),
    ) else {
        ctx.app.push_notice(
            SESSION_ARCHIVE_NOTICE_KEY,
            NoticeSeverity::Warn,
            "No persisted session to archive.",
        );
        return;
    };

    if let Err(err) = with_session_store(&store, |s| s.archive_session(&session_id)) {
        ctx.app.push_notice(
            SESSION_ARCHIVE_NOTICE_KEY,
            NoticeSeverity::Error,
            format!("Failed to archive session: {err}"),
        );
        return;
    }

    ctx.on_session_transition();
    reset_to_fresh_persisted_session(ctx);
    ctx.host.sync_context_metadata(ctx.app);
    ctx.app.push_notice(
        SESSION_ARCHIVE_NOTICE_KEY,
        NoticeSeverity::Info,
        "Archived session and started a new session.",
    );
}

fn reset_to_fresh_persisted_session<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    ctx.host.detach_session();
    ctx.app.clear_permission_cache();
    ctx.app.clear_session_id();
    ctx.app.refresh_recent_sessions();
    ctx.app.clear_transcript();
    ctx.state.turn_persistence.reset(0);
    update_peer_session_handle(ctx.app, &generate_session_id(), None);
}

pub(super) async fn handle_switch_session_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    session_id: &str,
) {
    if !guard_no_active_turn(ctx, "resume session") {
        return;
    }
    if ctx
        .app
        .side_chat()
        .and_then(|side| side.session_id.as_deref())
        == Some(session_id)
    {
        let prefix = ctx.app.command_prefix();
        ctx.app.push_notice(
            SESSION_RESUME_NOTICE_KEY,
            NoticeSeverity::Warn,
            format!("Close the side chat with {prefix}side close before resuming this session."),
        );
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_RESUME_NOTICE_KEY, "resuming") {
        return;
    }
    let resumed_record = load_session_record_async(ctx.app, session_id).await;
    let resumed_updated_at = resumed_record.as_ref().map(|record| record.updated_at);
    let switch_result = ctx.host.switch_session(session_id).await;
    if !apply_switch_session_result_with_record(
        ctx.app,
        session_id,
        resumed_record.as_ref(),
        switch_result,
    ) {
        return;
    }
    ctx.on_session_transition();
    ctx.host.sync_context_metadata(ctx.app);
    ctx.state.turn_persistence.reset(ctx.app.messages().len());
    ctx.app
        .record_activity(tokio::time::Instant::now().into_std());
    if let (Some(threshold), Some(updated_at)) = (
        ctx.app.tui_config().recap.effective_idle_duration(),
        resumed_updated_at,
    ) && !ctx.app.messages().is_empty()
        && is_session_older_than(updated_at, ctx.app.wall_clock_now_ms(), threshold)
    {
        ctx.app.mark_recapped_this_window();
        spawn_recap(
            ctx.app,
            &mut ctx.state.active_recap,
            ctx.host,
            &ctx.state.background_tx,
            false,
        );
    }
}

async fn load_session_record_async(app: &App, session_id: &str) -> Option<SessionRecord> {
    let store = app.session_store().cloned()?;
    let id = session_id.to_owned();
    with_session_store_async(&store, move |guard| guard.get_session(&id))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
fn load_session_record(app: &App, session_id: &str) -> Option<SessionRecord> {
    let store = app.session_store()?;
    with_session_store(store, |guard| {
        guard.get_session(session_id).map_err(|err| err.to_string())
    })
    .ok()
    .flatten()
}

#[cfg(test)]
pub(in crate::runner) fn handle_switch_session<W>(
    app: &mut App,
    session_id: &str,
    switch_session: &mut W,
) -> bool
where
    W: FnMut(&str) -> Result<(Vec<Message>, bool)>,
{
    let record = load_session_record(app, session_id);
    apply_switch_session_result_with_record(
        app,
        session_id,
        record.as_ref(),
        switch_session(session_id),
    )
}

fn apply_switch_session_result_with_record(
    app: &mut App,
    session_id: &str,
    record: Option<&SessionRecord>,
    result: Result<(Vec<Message>, bool)>,
) -> bool {
    match result {
        Ok((messages, has_summary)) => {
            let restored_cost = record.and_then(|record| record.cost_micros);
            let title = record
                .map(|record| record.title.clone())
                .filter(|title| !title.trim().is_empty());
            app.clear_pending_compact();
            app.clear_permission_cache();
            app.reset_usage_context();
            app.clear_plugin_notices();
            app.set_session_cost_micros(restored_cost);
            app.set_session_id(session_id.to_owned());
            app.replace_transcript_from_messages_with_compaction(messages, has_summary);
            update_peer_session_handle(app, session_id, title);
            app.push_system_message(format!("Resumed session {session_id}"));
            true
        }
        Err(err) => {
            app.push_system_message(format!("failed to resume session {session_id}: {err}"));
            false
        }
    }
}

pub(in crate::runner) fn ensure_agent_session(
    agent: &mut Agent,
    store: Option<&Arc<Mutex<SessionStore>>>,
    title: &str,
    model: &str,
    working_dir: &str,
) -> std::result::Result<Option<String>, String> {
    if let Some((_, id)) = agent.session() {
        return Ok(Some(id.to_owned()));
    }
    let Some(store) = store else {
        return Ok(None);
    };
    let id = generate_session_id();
    with_session_store(store, |s| s.create_session(&id, title, model, working_dir))?;
    agent.set_session(Arc::clone(store), id.clone());
    Ok(Some(id))
}

pub(in crate::runner) async fn switch_agent_session_async(
    agent: &mut Agent,
    store: Option<&Arc<Mutex<SessionStore>>>,
    session_id: &str,
) -> Result<(Vec<Message>, bool)> {
    let Some(store) = store else {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        }
        .into());
    };
    let id = session_id.to_owned();
    let history = with_session_store_async(store, move |guard| -> Result<(Vec<Message>, bool)> {
        if guard.get_session(&id)?.is_none() {
            return Err(SessionError::NotFound { id }.into());
        }
        Ok(guard.load_hydrated_active_history(&id)?)
    })
    .await?;
    agent.set_session_async(Arc::clone(store), session_id).await;
    Ok(history)
}

#[cfg(test)]
pub(in crate::runner) fn switch_agent_session(
    agent: &mut Agent,
    store: Option<&Arc<Mutex<SessionStore>>>,
    session_id: &str,
) -> Result<(Vec<Message>, bool)> {
    let Some(store) = store else {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        }
        .into());
    };
    let history = {
        let guard = lock_unpoisoned(store);
        if guard.get_session(session_id)?.is_none() {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            }
            .into());
        }
        guard.load_hydrated_active_history(session_id)?
    };
    agent.set_session(Arc::clone(store), session_id);
    Ok(history)
}

pub(super) async fn handle_fork_session_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    session_id: &str,
    at: ForkPoint,
    title: Option<&str>,
) {
    if !guard_no_active_turn(ctx, "fork session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_FORK_NOTICE_KEY, "forking") {
        return;
    }
    if let Some(len) =
        fork_and_switch_session(ctx.app, Some(session_id), at, title, true, ctx.host).await
    {
        ctx.on_session_transition();
        ctx.state.turn_persistence.reset(len);
    }
}

#[cfg(test)]
pub(in crate::runner) fn handle_fork_session<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    source_id: &str,
    at: ForkPoint,
    title: Option<&str>,
    host: &mut H,
) -> Option<usize> {
    futures_util::FutureExt::now_or_never(fork_and_switch_session(
        app,
        Some(source_id),
        at,
        title,
        true,
        host,
    ))
    .expect("sync test host future is immediately ready")
}

async fn fork_and_switch_session<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    source_id: Option<&str>,
    at: ForkPoint,
    title: Option<&str>,
    replace_messages: bool,
    host: &mut H,
) -> Option<usize> {
    let forked = match host.fork_session(source_id, at, title, false).await {
        Ok(Some(forked)) => forked,
        Ok(None) => {
            let notice = match source_id {
                Some(source_id) => {
                    format!("failed to fork session {source_id}: session persistence is disabled")
                }
                None => "Session persistence is disabled, cannot fork.".to_owned(),
            };
            app.push_system_message(notice);
            return None;
        }
        Err(err) => {
            app.push_system_message(format_fork_error(source_id, &err));
            return None;
        }
    };
    let new_id = forked.record.id;
    let new_title = (!forked.record.title.trim().is_empty()).then_some(forked.record.title);
    match host.switch_session(&new_id).await {
        Ok((messages, has_summary)) => {
            let persisted_len = messages.len();
            app.clear_pending_compact();
            app.clear_permission_cache();
            app.set_session_id(&new_id);
            app.set_session_cost_micros(forked.record.cost_micros);
            if replace_messages {
                app.reset_usage_context();
                app.replace_transcript_from_messages_with_compaction(messages, has_summary);
            } else if let Some(parent_id) = forked.record.parent_session_id.as_deref() {
                app.refresh_leading_compaction_summary(parent_id, &new_id);
            }
            sync_peer_session_metadata(app, &new_id, new_title);
            host.sync_context_metadata(app);
            let notice = match (source_id, title, at) {
                (Some(_), Some(fork_title), ForkPoint::BeforeCompaction(_)) => {
                    format!("Forked '{fork_title}' -> {new_id}")
                }
                (Some(source_id), _, _) => {
                    format!("Forked session {source_id} -> {new_id}")
                }
                (None, _, _) => format!("Forked session -> {new_id}"),
            };
            app.push_system_message(notice);
            Some(persisted_len)
        }

        Err(err) => {
            app.push_system_message(format!(
                "forked session {new_id}, but failed to switch: {err}"
            ));
            None
        }
    }
}

fn format_fork_error(source_id: Option<&str>, err: &anyhow::Error) -> String {
    if let Some(SessionError::InvalidRewindTarget {
        user_turn_index,
        available_turns,
        ..
    }) = err.downcast_ref::<SessionError>()
    {
        return if *available_turns == 0 {
            "No user turns available to fork.".to_owned()
        } else {
            let turn = user_turn_index + 1;
            format!("Turn {turn} not found (available: 1..={available_turns}).")
        };
    }
    match source_id {
        Some(source_id) => format!("failed to fork session {source_id}: {err}"),
        None => format!("fork failed: {err}"),
    }
}

pub(super) fn sync_peer_session_metadata(app: &mut App, session_id: &str, title: Option<String>) {
    let resolved_title = title.or_else(|| {
        let store = app.session_store()?;
        let guard = lock_unpoisoned(store);
        guard
            .get_session(session_id)
            .ok()
            .flatten()
            .map(|record| record.title)
            .filter(|title| !title.trim().is_empty())
    });
    update_peer_session_handle(app, session_id, resolved_title);
}

fn update_peer_session_handle(app: &mut App, session_id: &str, title: Option<String>) {
    if let Some(handle) = app.peer_handle_mut()
        && let Err(err) = handle.update_session(session_id, title)
    {
        tracing::warn!(
            session_id = %session_id,
            error = %err,
            "failed to sync peer session metadata"
        );
    }
}

fn guard_no_active_turn<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    action_label: &str,
) -> bool {
    let reason = if ctx.state.active_turn.stream.is_some() || ctx.app.is_busy() {
        "the agent is busy"
    } else if ctx.app.pending_submit().is_some() {
        "a prompt is queued"
    } else {
        return true;
    };
    ctx.app.push_notice(
        BUSY_COMMAND_NOTICE_KEY,
        NoticeSeverity::Warn,
        format!("Cannot {action_label} while {reason}."),
    );
    false
}

async fn effective_persisted_prefix_len(
    app: &App,
    turn_persistence: TurnPersistence,
) -> Option<usize> {
    let base = turn_persistence.prefix_len();
    if !turn_persistence.has_unsaved_turn() {
        return Some(base);
    }
    let (Some(store), Some(session_id)) = (
        app.session_store().cloned(),
        app.session_id().map(str::to_owned),
    ) else {
        return Some(base);
    };
    with_session_store_async(&store, move |s| {
        Ok::<_, SessionError>(s.load_active_messages(&session_id)?.len())
    })
    .await
    .ok()
    .map(|store_len| base.max(store_len))
}

impl<B: Backend, H: RunnerHost<B>> LoopContext<'_, B, H> {
    fn on_session_transition(&mut self) {
        self.state.active_idle_compact.cancel_and_clear();
        cancel_active_recap(self.app, &mut self.state.active_recap);
        self.state.advance_session_generation();
        request_today_cost_refresh(self.app, self.state);
    }
}

fn retry_unsaved_turn_before_transition<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    notice_key: &'static str,
    action_gerund: &str,
) -> bool {
    let Some(compacted) = ctx.state.turn_persistence.unsaved_compacted() else {
        return true;
    };
    if ctx.app.messages().len() <= ctx.state.turn_persistence.prefix_len() {
        return true;
    }
    if ctx.app.session_id().is_none() && ctx.app.session_store().is_some() {
        let initial_title = ctx
            .app
            .messages()
            .iter()
            .filter(|message| is_user_turn(message))
            .find_map(derive_session_title_from_message)
            .unwrap_or_else(|| DEFAULT_SESSION_TITLE.to_owned());
        match ctx.host.ensure_session(
            &initial_title,
            ctx.app.model(),
            ctx.app.cwd().unwrap_or("."),
        ) {
            Ok(Some(new_id)) => {
                ctx.app.set_session_id(new_id.clone());
                sync_peer_session_metadata(ctx.app, &new_id, Some(initial_title));
            }
            Ok(None) => return true,
            Err(err) => {
                ctx.app.push_notice(
                    notice_key,
                    NoticeSeverity::Error,
                    format!("Failed to persist session before {action_gerund}: {err}"),
                );
                return false;
            }
        }
    }
    match ctx.host.persist_turn_messages(
        ctx.app.messages(),
        ctx.state.turn_persistence.prefix_len(),
        compacted,
    ) {
        Ok(()) => {
            ctx.state.turn_persistence.reset(ctx.app.messages().len());
            true
        }
        Err(err) => {
            ctx.app.push_notice(
                notice_key,
                NoticeSeverity::Error,
                format!("Failed to persist session before {action_gerund}: {err}"),
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use ox_core::session::SessionError;

    use super::format_fork_error;

    #[test]
    fn format_fork_error_uses_one_based_turn_numbers_for_invalid_targets() {
        let out_of_range = anyhow::Error::new(SessionError::InvalidRewindTarget {
            session_id: "s-1".into(),
            user_turn_index: 4,
            available_turns: 2,
        });
        assert_eq!(
            format_fork_error(None, &out_of_range),
            "Turn 5 not found (available: 1..=2)."
        );

        let empty = anyhow::Error::new(SessionError::InvalidRewindTarget {
            session_id: "s-1".into(),
            user_turn_index: 0,
            available_turns: 0,
        });
        assert_eq!(
            format_fork_error(Some("s-1"), &empty),
            "No user turns available to fork."
        );

        let generic = anyhow!("disk full");
        assert_eq!(
            format_fork_error(Some("s-1"), &generic),
            "failed to fork session s-1: disk full"
        );
        assert_eq!(format_fork_error(None, &generic), "fork failed: disk full");
    }
}
