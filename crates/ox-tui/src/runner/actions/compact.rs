use ox_core::agent::AgentEvent;
use ox_core::compaction::{CompactionError, CompactionTrigger, format_nothing_to_compact};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::turns::start_agent_turn;
use crate::app::{App, FullscreenMode};
use crate::notices::{Notice, NoticeSeverity};
use crate::runner::events::flush_pending_injected_shells;
use crate::runner::host::CompactPrepared;
use crate::runner::recap::{RECAP_NOTICE_KEY, build_recap_params};
use crate::runner::{
    ActiveBackgroundOp, BackgroundEvent, CompactOutcome, CompactResult, LoopContext, LoopState,
    RecapOutcome, RunnerHost,
};

pub(super) fn handle_compact_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    focus: Option<String>,
) {
    ctx.state.active_idle_compact.cancel_and_clear();
    spawn_manual_compact(
        ctx.app,
        &mut ctx.state.active_manual_compact,
        ctx.host,
        &ctx.state.background_tx,
        focus,
    );
}

fn spawn_manual_compact<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_manual_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    focus: Option<String>,
) {
    if spawn_detached_compact(
        app,
        active_manual_compact,
        host,
        tx,
        CompactionTrigger::Manual,
        focus,
    ) {
        app.begin_manual_compaction();
    } else {
        apply_compact_result(
            app,
            Err(CompactionError::NothingToCompact),
            host.compaction_keep_recent_tokens(),
        );
    }
}

pub(in crate::runner) fn apply_compact_result(
    app: &mut App,
    result: CompactResult,
    keep_recent_tokens: u64,
) {
    match result {
        Ok((messages, outcome)) => {
            app.apply_agent_event(AgentEvent::Compacted {
                before_messages: outcome.before_messages,
                after_messages: outcome.after_messages,
                summary_chars: outcome.summary.chars().count(),
                trigger: outcome.trigger,
                messages,
            });
        }

        Err(CompactionError::NothingToCompact) => {
            app.push_root_system_message(format_nothing_to_compact(keep_recent_tokens));
        }

        Err(err) => {
            app.push_root_system_message(format!("compaction failed: {err}"));
        }
    }
}

pub(in crate::runner) fn spawn_idle_compact<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    app.mark_idle_compacted();
    _ = spawn_detached_compact(
        app,
        active_idle_compact,
        host,
        tx,
        CompactionTrigger::Auto,
        None,
    );
}

fn spawn_detached_compact<B: Backend, H: RunnerHost<B>>(
    app: &App,
    active_op: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    trigger: CompactionTrigger,
    focus: Option<String>,
) -> bool {
    let (generation, cancel) = active_op.start();
    let Some(fut) = host.start_compact(app.root_messages().to_vec(), trigger, focus, cancel) else {
        active_op.cancel_and_clear();
        return false;
    };
    let manual = matches!(trigger, CompactionTrigger::Manual);
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(result) = fut.await {
            _ = tx.send(BackgroundEvent::Compact(Box::new(CompactOutcome {
                generation,
                manual,
                result,
            })));
        }
    });
    true
}

pub(in crate::runner) async fn apply_compact_outcome<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    outcome: CompactOutcome,
    state: &mut LoopState,
    host: &mut H,
) {
    if outcome.manual {
        if !state
            .active_manual_compact
            .take_if_matching(outcome.generation)
        {
            return;
        }
        let pending_submit = match outcome.result {
            Ok(CompactPrepared::Daemon { .. }) => {
                let pending = app.finish_manual_compaction();
                sync_after_compaction(app, state, host);
                pending
            }
            Ok(prepared) => {
                if prepared.matches_history(app.root_messages()) {
                    let mut messages = app.root_messages().to_vec();
                    let committed = host
                        .commit_compact(prepared, &mut messages)
                        .await
                        .map(|compaction| (messages, compaction));
                    let compacted = committed.is_ok();
                    apply_compact_result(app, committed, host.compaction_keep_recent_tokens());
                    let pending = app.finish_manual_compaction();
                    if compacted {
                        sync_after_compaction(app, state, host);
                    }
                    pending
                } else {
                    app.finish_manual_compaction()
                }
            }
            Err(err) => {
                apply_compact_result(app, Err(err), host.compaction_keep_recent_tokens());
                app.finish_manual_compaction()
            }
        };
        _ = flush_pending_injected_shells(app, state, host).await;
        if let Some(pending) = pending_submit
            && !app.root_is_busy()
        {
            let messages = app.submit_user_blocks_with_display(
                pending.content,
                pending.loaded_skills,
                pending.display_content,
            );
            start_agent_turn(app, messages, &mut state.active_turn, host).await;
        }
        return;
    }

    if !state
        .active_idle_compact
        .take_if_matching(outcome.generation)
        || app.root_is_busy()
        || app
            .fullscreen()
            .is_some_and(FullscreenMode::is_rewind_active)
    {
        return;
    }
    match outcome.result {
        Ok(CompactPrepared::Daemon { .. }) => {
            sync_after_compaction(app, state, host);
        }
        Ok(prepared) => {
            if !prepared.matches_history(app.root_messages()) {
                return;
            }
            let mut messages = app.root_messages().to_vec();
            match host.commit_compact(prepared, &mut messages).await {
                Ok(compaction) => {
                    apply_compact_result(
                        app,
                        Ok((messages, compaction)),
                        host.compaction_keep_recent_tokens(),
                    );
                    sync_after_compaction(app, state, host);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to commit idle auto-compaction");
                }
            }
        }
        Err(CompactionError::NothingToCompact) => {}
        Err(err) => {
            tracing::warn!(error = %err, "idle auto-compaction failed");
        }
    }
}

fn sync_after_compaction<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    state: &mut LoopState,
    host: &H,
) {
    if app.session_store().is_none() || app.root_session_id().is_some() {
        state.turn_persistence.reset(app.root_messages().len());
    }
    host.sync_context_metadata(app);
}

pub(super) fn handle_recap_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    manual: bool,
) {
    spawn_recap(
        ctx.app,
        &mut ctx.state.active_recap,
        ctx.host,
        &ctx.state.background_tx,
        manual,
    );
}

pub(in crate::runner) fn spawn_recap<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_recap: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    manual: bool,
) {
    if !manual && app.root_is_busy() {
        return;
    }
    if app.root_messages().is_empty() {
        if manual {
            app.push_root_system_message("Nothing to recap yet.");
        }
        return;
    }
    let params = build_recap_params(
        app.root_messages(),
        app.root_session_id(),
        &app.tui_config().recap,
    );
    let (generation, cancel) = active_recap.start();
    let Some(fut) = host.start_complete(params, cancel) else {
        cancel_active_recap(app, active_recap);
        if manual {
            app.push_root_system_message("Recap is unavailable for this host.");
        }
        return;
    };
    if manual {
        app.upsert_notice(Notice::new(
            RECAP_NOTICE_KEY,
            NoticeSeverity::Info,
            "Generating session recap...",
        ));
    }
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(result) = fut.await {
            _ = tx.send(BackgroundEvent::Recap(RecapOutcome {
                generation,
                manual,
                result,
            }));
        }
    });
}

pub(in crate::runner) fn cancel_active_recap(app: &mut App, active_recap: &mut ActiveBackgroundOp) {
    active_recap.cancel_and_clear();
    app.remove_notice(RECAP_NOTICE_KEY);
}

pub(in crate::runner) fn apply_recap_outcome(
    app: &mut App,
    outcome: RecapOutcome,
    active_recap: &mut ActiveBackgroundOp,
) {
    if !active_recap.take_if_matching(outcome.generation) {
        return;
    }
    app.remove_notice(RECAP_NOTICE_KEY);
    if !outcome.manual && app.root_is_busy() {
        return;
    }
    match outcome.result {
        Ok(res) => {
            let trimmed = res.content.trim();
            if trimmed.is_empty() {
                if outcome.manual {
                    app.push_root_system_message("Recap returned an empty response.");
                }
            } else {
                app.push_recap_card(trimmed);
            }
        }
        Err(err) => {
            if outcome.manual {
                app.push_root_system_message(format!("recap failed: {err}"));
            } else {
                tracing::warn!(error = %err, "automatic on-return recap failed");
            }
        }
    }
}
