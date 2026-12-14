//! Manual and automatic conversation compaction for [`Agent`].

use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use super::tools::{inject_pinned_skills, preloaded_skills};
use super::{
    Agent, AgentConfig, AgentEvent, AgentRuntime, CompactionConfirmContext, LoopState, RunContext,
    SystemPromptRefresher, append_system_context,
};
use crate::compaction::{
    CompactRequest, CompactionError, CompactionOutcome, CompactionTrigger,
    MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS, attach_archive_pointer, compact_messages,
    find_cut_point, prune_deferred_tools,
};
use crate::config::CompactionMode;
use crate::hooks::{HookInput, HookOutcome, HookRunner};
use crate::message::Message;
use crate::plugin::PluginManager;
use crate::session::{SessionError, SessionStore};

/// Minimum number of model turns required between automatic compaction attempts.
pub const DEFAULT_AUTO_COMPACT_COOLDOWN_TURNS: usize = 3;

/// Per-run loop guard preventing repeated automatic compaction attempts when cooldown has not
/// elapsed, usage remains above threshold after compaction, or the user declined confirmation.
#[derive(Debug, Default)]
pub(super) struct AutoCompactionGuard {
    last_attempt_turn: Option<usize>,
    awaiting_post_compaction_usage: bool,
    high_water_locked: bool,
    declined_in_run: bool,
}

impl AutoCompactionGuard {
    pub(super) fn can_attempt(&self, current_turn: usize) -> bool {
        if self.declined_in_run || self.high_water_locked {
            return false;
        }
        if let Some(last_turn) = self.last_attempt_turn
            && current_turn.saturating_sub(last_turn) < DEFAULT_AUTO_COMPACT_COOLDOWN_TURNS
        {
            return false;
        }
        true
    }

    pub(super) const fn record_compacted(&mut self, current_turn: usize) {
        self.last_attempt_turn = Some(current_turn);
        self.awaiting_post_compaction_usage = true;
    }

    pub(super) const fn record_failed(&mut self, current_turn: usize) {
        self.last_attempt_turn = Some(current_turn);
    }

    pub(super) const fn record_declined(&mut self) {
        self.declined_in_run = true;
    }

    pub(super) const fn lock_for_run(&mut self) {
        self.declined_in_run = true;
    }

    pub(super) const fn observe_turn_usage(&mut self, context_fill: u64, threshold: u64) {
        if context_fill < threshold {
            self.awaiting_post_compaction_usage = false;
            self.high_water_locked = false;
        } else if self.awaiting_post_compaction_usage {
            self.awaiting_post_compaction_usage = false;
            self.high_water_locked = true;
        }
    }
}

impl Agent {
    /// Fires [`HookEvent::PreCompact`](crate::hooks::HookEvent::PreCompact) hooks and returns any
    /// injected compaction guidance.
    pub async fn run_pre_compact_hooks(
        &self,
        trigger: CompactionTrigger,
        custom_instructions: Option<&str>,
    ) -> Option<String> {
        run_pre_compact_hooks_inner(
            &self.runtime.hooks,
            &self.runtime.tool_ctx.cwd,
            self.runtime.session.as_ref().map(|(_, id)| id.as_str()),
            trigger,
            custom_instructions,
        )
        .await
    }

    /// Compacts `messages` in place, persisting a non-destructive compaction record when a
    /// [`SessionStore`] is attached and refreshing [`AgentConfig::system`] when a
    /// [`SystemPromptRefresher`] is configured.
    pub async fn compact(
        &mut self,
        messages: &mut Vec<Message>,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome, CompactionError> {
        let (mut next_messages, mut outcome) =
            run_compaction(&self.runtime, &self.config, messages, trigger, focus).await?;

        if let Some((store, session_id)) = &self.runtime.session {
            persist_compaction(store, session_id, &mut outcome, &mut next_messages)?;
        }

        *messages = next_messages;
        refresh_system_prompt(self.runtime.system_refresher.as_ref(), &mut self.config);

        Ok(outcome)
    }

    /// Rebuilds [`AgentConfig::system`] via the configured [`SystemPromptRefresher`] (when set)
    /// and clears any cached [`AgentConfig::system_breakdown`] so metadata callers re-estimate
    /// from the refreshed prompt.
    pub fn refresh_system_prompt(&mut self) {
        refresh_system_prompt(self.runtime.system_refresher.as_ref(), &mut self.config);
    }
}

impl LoopState {
    pub(super) async fn maybe_auto_compact(&mut self, cancel: Option<&CancellationToken>) {
        if !self.config.compaction.auto_compaction_enabled() {
            return;
        }
        let Some(context_window) = self.config.context_window else {
            return;
        };
        let threshold_tokens = self.config.compaction.effective_threshold(context_window);
        if self.last_context_fill < threshold_tokens {
            return;
        }
        if !self.auto_compaction_guard.can_attempt(self.turns) {
            return;
        }

        let Some(cut) = find_cut_point(&self.messages, self.config.compaction.keep_recent_tokens)
        else {
            return;
        };
        if self
            .ctx
            .runtime
            .plugins
            .as_deref()
            .and_then(PluginManager::find_compactor)
            .is_none()
        {
            tracing::warn!("automatic compaction skipped: no compaction plugin available");
            self.auto_compaction_guard.lock_for_run();
            return;
        }

        if self.config.compaction.effective_mode() == CompactionMode::Confirm {
            let confirm_ctx = CompactionConfirmContext {
                context_tokens: self.last_context_fill,
                context_window,
                threshold_tokens,
                messages_to_compact: cut,
                total_messages: self.messages.len(),
            };
            if !confirm_auto_compaction(
                &self.ctx,
                &confirm_ctx,
                &mut self.auto_compaction_guard,
                cancel,
            )
            .await
            {
                return;
            }
        }

        match run_compaction(
            &self.ctx.runtime,
            &self.config,
            &self.messages,
            CompactionTrigger::Auto,
            None,
        )
        .await
        {
            Ok((next_messages, outcome)) => self.apply_auto_compaction(next_messages, outcome),

            Err(CompactionError::NothingToCompact) => {}

            Err(err) => {
                self.auto_compaction_guard.record_failed(self.turns);
                tracing::warn!(
                    error = %err,
                    "auto-compaction failed, continuing without compacting"
                );
            }
        }
    }

    fn apply_auto_compaction(
        &mut self,
        mut next_messages: Vec<Message>,
        mut outcome: CompactionOutcome,
    ) {
        if let Some((store, session_id)) = &self.ctx.runtime.session
            && let Err(err) =
                persist_compaction(store, session_id, &mut outcome, &mut next_messages)
        {
            tracing::warn!(error = %err, "failed to persist auto-compaction record");
        }
        self.messages = next_messages;
        self.loaded_skills = preloaded_skills(&self.ctx.runtime.skills);
        self.active_deferred_tools = prune_deferred_tools(
            &self.active_deferred_tools,
            &self.ctx.runtime.tools,
            MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS,
        );
        refresh_system_prompt(self.ctx.runtime.system_refresher.as_ref(), &mut self.config);
        inject_pinned_skills(
            &self.ctx.runtime.skills,
            &self.config.pinned_skills,
            &mut self.config.system,
            &mut self.loaded_skills,
        );
        if let Some(session_ctx) = self.session_start_context.as_deref() {
            append_system_context(&mut self.config.system, session_ctx);
        }
        self.last_context_fill = 0;
        self.auto_compaction_guard.record_compacted(self.turns);
        _ = self.ctx.tx.send(AgentEvent::Compacted {
            before_messages: outcome.before_messages,
            after_messages: outcome.after_messages,
            summary_chars: outcome.summary.chars().count(),
            trigger: CompactionTrigger::Auto,
        });
    }
}

async fn confirm_auto_compaction(
    ctx: &RunContext,
    confirm_ctx: &CompactionConfirmContext,
    guard: &mut AutoCompactionGuard,
    cancel: Option<&CancellationToken>,
) -> bool {
    let Some(handler) = &ctx.runtime.compaction_confirm_handler else {
        tracing::warn!(
            "auto-compaction confirmation required but no handler is attached; skipping"
        );
        guard.record_declined();
        return false;
    };
    let confirmed = match cancel {
        Some(token) => tokio::select! {
            () = token.cancelled() => return false,
            approved = handler.confirm(confirm_ctx) => approved,
        },
        None => handler.confirm(confirm_ctx).await,
    };
    if !confirmed {
        guard.record_declined();
    }
    confirmed
}

async fn run_compaction(
    runtime: &AgentRuntime,
    config: &AgentConfig,
    messages: &[Message],
    trigger: CompactionTrigger,
    focus: Option<&str>,
) -> Result<(Vec<Message>, CompactionOutcome), CompactionError> {
    let hook_guidance = run_pre_compact_hooks_inner(
        &runtime.hooks,
        &runtime.tool_ctx.cwd,
        runtime.session.as_ref().map(|(_, id)| id.as_str()),
        trigger,
        focus,
    )
    .await;
    let req = CompactRequest {
        model: &config.model,
        cwd: &runtime.tool_ctx.cwd,
        config: &config.compaction,
        skills: &runtime.skills,
        pinned_skills: &config.pinned_skills,
        plugins: runtime.plugins.as_deref(),
        trigger,
        focus,
        hook_guidance: hook_guidance.as_deref(),
    };
    compact_messages(&req, messages).await
}

fn refresh_system_prompt(refresher: Option<&SystemPromptRefresher>, config: &mut AgentConfig) {
    if let Some(refresher) = refresher {
        config.system = refresher();
        config.system_breakdown = None;
    }
}

async fn run_pre_compact_hooks_inner(
    hooks: &HookRunner,
    cwd: &Path,
    session_id: Option<&str>,
    trigger: CompactionTrigger,
    custom_instructions: Option<&str>,
) -> Option<String> {
    if hooks.is_empty() {
        return None;
    }
    let input = HookInput::pre_compact(
        cwd,
        session_id.map(ToOwned::to_owned),
        Some(trigger.as_str().to_owned()),
        custom_instructions.map(ToOwned::to_owned),
    );
    match hooks.run(&input).await {
        HookOutcome::Allow { system_message, .. } => system_message,
        HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
    }
}

fn persist_compaction(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    outcome: &mut CompactionOutcome,
    next_messages: &mut [Message],
) -> Result<(), SessionError> {
    let guard = crate::lock_unpoisoned(store);
    let stored = guard.load_messages(session_id)?;
    let latest = guard.latest_compaction(session_id)?;

    let up_to_seq = if let Some(prev) = latest {
        // Active history had [prev_summary, ...stored[seq > prev.up_to_seq]].
        // `compacted_prefix_len` includes the leading summary message at index 0.
        let tail_count = outcome.compacted_prefix_len.saturating_sub(1);
        if tail_count == 0 {
            prev.up_to_seq
        } else {
            stored
                .iter()
                .filter(|m| m.seq > prev.up_to_seq)
                .nth(tail_count - 1)
                .map_or(prev.up_to_seq, |m| m.seq)
        }
    } else {
        let idx = outcome.compacted_prefix_len.saturating_sub(1);
        let Some(msg) = stored.get(idx) else {
            return Ok(());
        };
        msg.seq
    };

    let start_seq = stored.first().map_or(0, |m| m.seq);
    let summary = attach_archive_pointer(&outcome.summary, session_id, start_seq, up_to_seq);
    _ = guard.record_compaction(session_id, up_to_seq, &summary, outcome.trigger.as_str())?;
    outcome.summary.clone_from(&summary);
    if let Some(first) = next_messages.first_mut() {
        *first = Message::user(summary);
    }
    Ok(())
}
