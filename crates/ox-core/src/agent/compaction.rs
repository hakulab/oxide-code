//! Manual and automatic conversation compaction for [`Agent`].

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::tools::{inject_pinned_skills, preloaded_skills};
use super::{
    Agent, AgentConfig, AgentEvent, AgentRuntime, LoopState, SystemPromptRefresher,
    append_system_context, is_cancelled,
};
use crate::compaction::{
    CompactRequest, CompactionError, CompactionOutcome, CompactionTrigger,
    MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS, attach_archive_pointer, compact_messages,
    extract_prior_summary, find_cut_point, prune_deferred_tools,
};
use crate::hooks::{HookEvent, HookInput, HookOutcome, HookRunner};
use crate::message::Message;
use crate::plugin::PluginManager;
use crate::retry::exponential_backoff;
use crate::session::{SessionError, SessionStore};

/// Output of a detached compaction run ready to be committed via [`Agent::commit_compaction`].
pub struct PreparedCompaction {
    original_messages: Vec<Message>,
    next_messages: Vec<Message>,
    outcome: CompactionOutcome,
}

impl PreparedCompaction {
    /// Returns `true` when `messages` still equals the exact snapshot this compaction was
    /// prepared from.
    #[must_use]
    pub fn matches_history(&self, messages: &[Message]) -> bool {
        self.original_messages == messages
    }
}

const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(4);

/// Session-scoped automatic compaction state persisted across consecutive [`Agent::run`] calls.
#[derive(Debug, Default)]
pub(super) struct AutoCompactionState {
    pub(super) last_context_fill: u64,
    pub(super) guard: AutoCompactionGuard,
}

/// High-water circuit breaker preventing repeated automatic compaction attempts when usage remains
/// at or above the threshold after compaction or after exhausted retry attempts.
#[derive(Debug, Default)]
pub(super) struct AutoCompactionGuard {
    awaiting_post_compaction_usage: bool,
    high_water_locked: bool,
}

impl AutoCompactionGuard {
    pub(super) const fn can_attempt(&self) -> bool {
        !self.high_water_locked
    }

    pub(super) const fn record_compacted(&mut self) {
        self.awaiting_post_compaction_usage = true;
    }

    pub(super) const fn trip_high_water(&mut self) {
        self.awaiting_post_compaction_usage = false;
        self.high_water_locked = true;
    }

    /// Updates breaker state from the latest turn's `context_fill` against `threshold`.
    ///
    /// Returns `true` when post-compaction usage stayed at or above `threshold` and just tripped
    /// the high-water breaker.
    pub(super) const fn observe_turn_usage(&mut self, context_fill: u64, threshold: u64) -> bool {
        if threshold == 0 {
            return false;
        }
        if context_fill < threshold {
            self.awaiting_post_compaction_usage = false;
            self.high_water_locked = false;
            false
        } else if self.awaiting_post_compaction_usage {
            self.awaiting_post_compaction_usage = false;
            self.high_water_locked = true;
            true
        } else {
            false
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
        let session_id = self.runtime.session_id();
        run_pre_compact_hooks_inner(
            &self.runtime.hooks,
            &self.runtime.tool_ctx.cwd,
            self.runtime.tool_ctx.trusted,
            session_id.as_deref(),
            trigger,
            custom_instructions,
        )
        .await
    }

    /// Compacts `messages` in place, persisting a non-destructive compaction record when a
    /// [`SessionStore`] is attached and refreshing [`AgentConfig::system`] and
    /// [`AgentConfig::system_breakdown`] when a [`SystemPromptRefresher`] is configured.
    pub async fn compact(
        &mut self,
        messages: &mut Vec<Message>,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome, CompactionError> {
        let (next_messages, outcome) = Box::pin(run_compaction(
            &self.runtime,
            &self.config,
            messages,
            trigger,
            focus,
        ))
        .await?;
        self.apply_and_persist_compaction(None, next_messages, outcome, messages)
    }

    /// Runs cancellable compaction without borrowing `self`, returning a [`PreparedCompaction`]
    /// for [`Agent::commit_compaction`] or `None` when `cancel` fires first.
    pub fn compact_detached(
        &self,
        messages: Vec<Message>,
        trigger: CompactionTrigger,
        focus: Option<String>,
        cancel: CancellationToken,
    ) -> impl Future<Output = Option<Result<PreparedCompaction, CompactionError>>> + Send + 'static
    {
        let runtime = self.runtime.clone();
        let config = self.config.clone();
        async move {
            let result = Box::pin(run_compaction_cancellable(
                &runtime,
                &config,
                &messages,
                trigger,
                focus.as_deref(),
                Some(&cancel),
            ))
            .await?;
            Some(result.map(|(next_messages, outcome)| PreparedCompaction {
                original_messages: messages,
                next_messages,
                outcome,
            }))
        }
    }

    /// Persists and applies a [`PreparedCompaction`] produced by [`Agent::compact_detached`].
    pub fn commit_compaction(
        &mut self,
        prepared: PreparedCompaction,
        messages: &mut Vec<Message>,
    ) -> Result<CompactionOutcome, CompactionError> {
        let PreparedCompaction {
            original_messages,
            next_messages,
            outcome,
        } = prepared;
        self.apply_and_persist_compaction(
            Some(&original_messages),
            next_messages,
            outcome,
            messages,
        )
    }

    fn apply_and_persist_compaction(
        &mut self,
        original_messages: Option<&[Message]>,
        mut next_messages: Vec<Message>,
        mut outcome: CompactionOutcome,
        messages: &mut Vec<Message>,
    ) -> Result<CompactionOutcome, CompactionError> {
        if let Some((store, session_id)) = &self.runtime.session {
            persist_compaction(
                store,
                session_id,
                original_messages.unwrap_or(messages.as_slice()),
                None,
                &mut outcome,
                &mut next_messages,
            )?;
        }

        *messages = next_messages;
        self.reset_context_fill();
        _ = refresh_system_prompt(self.runtime.system_refresher.as_ref(), &mut self.config);

        Ok(outcome)
    }

    /// Rebuilds [`AgentConfig::system`] and [`AgentConfig::system_breakdown`] via the configured
    /// [`SystemPromptRefresher`] (when set).
    pub fn refresh_system_prompt(&mut self) {
        _ = refresh_system_prompt(self.runtime.system_refresher.as_ref(), &mut self.config);
    }
}

impl LoopState {
    pub(super) async fn maybe_auto_compact(&mut self, cancel: Option<&CancellationToken>) {
        if !self.config.compaction.enabled {
            return;
        }
        let Some(context_window) = self.config.context_window else {
            return;
        };
        let threshold_tokens = self.config.compaction.effective_threshold(context_window);
        {
            let state = crate::lock_unpoisoned(&self.ctx.runtime.auto_compaction_state);
            if threshold_tokens == 0
                || state.last_context_fill < threshold_tokens
                || !state.guard.can_attempt()
            {
                return;
            }
        }
        if find_cut_point(&self.messages, self.config.compaction.keep_recent_tokens).is_none() {
            return;
        }
        if self
            .ctx
            .runtime
            .plugins
            .as_deref()
            .and_then(PluginManager::find_compactor)
            .is_none()
        {
            tracing::warn!("automatic compaction skipped: no compaction plugin available");
            return;
        }

        let max_attempts = self.config.compaction.effective_max_attempts();
        for attempt in 1..=max_attempts {
            if is_cancelled(cancel) {
                return;
            }

            _ = self.ctx.tx.send(AgentEvent::Compacting {
                attempt,
                max_attempts,
            });

            let Some(result) = run_compaction_cancellable(
                &self.ctx.runtime,
                &self.config,
                &self.messages,
                CompactionTrigger::Auto,
                None,
                cancel,
            )
            .await
            else {
                return;
            };

            match result {
                Ok((next_messages, outcome)) => {
                    self.apply_auto_compaction(next_messages, outcome, attempt);
                    return;
                }

                Err(CompactionError::NothingToCompact) => return,

                Err(err) => {
                    if attempt < max_attempts {
                        let backoff_index = usize::try_from(attempt - 1).unwrap_or(usize::MAX);
                        let delay = exponential_backoff(backoff_index).min(MAX_RETRY_BACKOFF);
                        tracing::warn!(
                            attempt,
                            max_attempts,
                            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                            error = %err,
                            "auto-compaction attempt failed, retrying after backoff"
                        );
                        if !sleep_cancellable(delay, cancel).await {
                            return;
                        }
                    } else {
                        crate::lock_unpoisoned(&self.ctx.runtime.auto_compaction_state)
                            .guard
                            .trip_high_water();
                        tracing::warn!(
                            attempts = max_attempts,
                            error = %err,
                            "auto-compaction failed after exhausting attempts, continuing without compacting"
                        );
                        _ = self.ctx.tx.send(AgentEvent::CompactionFailed {
                            error: err.to_string(),
                            attempts: max_attempts,
                        });
                    }
                }
            }
        }
    }

    fn apply_auto_compaction(
        &mut self,
        mut next_messages: Vec<Message>,
        mut outcome: CompactionOutcome,
        attempt: u32,
    ) {
        if let Some((store, session_id)) = &self.ctx.runtime.session {
            match persist_compaction(
                store,
                session_id,
                &self.messages,
                Some(self.persisted_prefix_len),
                &mut outcome,
                &mut next_messages,
            ) {
                Ok(()) => self.persisted_prefix_len = next_messages.len(),
                Err(err) => {
                    crate::lock_unpoisoned(&self.ctx.runtime.auto_compaction_state)
                        .guard
                        .trip_high_water();
                    tracing::warn!(error = %err, "failed to persist auto-compaction record");
                    _ = self.ctx.tx.send(AgentEvent::CompactionFailed {
                        error: err.to_string(),
                        attempts: attempt,
                    });
                    return;
                }
            }
        }
        self.messages = next_messages;
        self.loaded_skills = preloaded_skills(&self.ctx.runtime.skills);
        self.active_deferred_tools = prune_deferred_tools(
            &self.active_deferred_tools,
            &self.ctx.runtime.tools,
            MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS,
        );
        if refresh_system_prompt(self.ctx.runtime.system_refresher.as_ref(), &mut self.config) {
            inject_pinned_skills(
                &self.ctx.runtime.skills,
                &self.config.pinned_skills,
                &mut self.config.system,
                &mut self.loaded_skills,
            );
            if let Some(session_ctx) = self.session_start_context.as_deref() {
                append_system_context(&mut self.config.system, session_ctx);
            }
        } else {
            for raw_name in &self.config.pinned_skills {
                let name = raw_name.trim();
                if !name.is_empty() && self.ctx.runtime.skills.get(name).is_some() {
                    self.loaded_skills.insert(name.to_owned());
                }
            }
        }
        {
            let mut state = crate::lock_unpoisoned(&self.ctx.runtime.auto_compaction_state);
            state.last_context_fill = 0;
            state.guard.record_compacted();
        }
        _ = self.ctx.tx.send(AgentEvent::Compacted {
            before_messages: outcome.before_messages,
            after_messages: outcome.after_messages,
            summary_chars: outcome.summary.chars().count(),
            trigger: CompactionTrigger::Auto,
            messages: self.messages.clone(),
        });
    }
}

async fn run_compaction_cancellable(
    runtime: &AgentRuntime,
    config: &AgentConfig,
    messages: &[Message],
    trigger: CompactionTrigger,
    focus: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> Option<Result<(Vec<Message>, CompactionOutcome), CompactionError>> {
    tokio::select! {
        biased;
        () = crate::cancelled_or_pending(cancel) => None,
        result = run_compaction(runtime, config, messages, trigger, focus) => Some(result),
    }
}

async fn sleep_cancellable(delay: Duration, cancel: Option<&CancellationToken>) -> bool {
    tokio::select! {
        biased;
        () = crate::cancelled_or_pending(cancel) => false,
        () = tokio::time::sleep(delay) => true,
    }
}

async fn run_compaction(
    runtime: &AgentRuntime,
    config: &AgentConfig,
    messages: &[Message],
    trigger: CompactionTrigger,
    focus: Option<&str>,
) -> Result<(Vec<Message>, CompactionOutcome), CompactionError> {
    let session_id = runtime.session_id();
    let hook_guidance = run_pre_compact_hooks_inner(
        &runtime.hooks,
        &runtime.tool_ctx.cwd,
        runtime.tool_ctx.trusted,
        session_id.as_deref(),
        trigger,
        focus,
    )
    .await;
    let req = CompactRequest {
        model: &config.model,
        cwd: &runtime.tool_ctx.cwd,
        trusted: runtime.tool_ctx.trusted.unwrap_or(false),
        config: &config.compaction,
        skills: &runtime.skills,
        pinned_skills: &config.pinned_skills,
        plugins: runtime.plugins.as_deref(),
        trigger,
        focus,
        hook_guidance: hook_guidance.as_deref(),
    };
    let stored;
    let prior_summary = if let Some((store, id)) = &runtime.session {
        stored = crate::lock_unpoisoned(store).latest_compaction(id)?;
        stored
            .as_ref()
            .filter(|record| messages.first() == Some(&Message::user(&record.summary)))
            .map(|record| extract_prior_summary(messages).unwrap_or(&record.summary))
    } else {
        extract_prior_summary(messages)
    };
    compact_messages(&req, messages, prior_summary).await
}

fn refresh_system_prompt(
    refresher: Option<&SystemPromptRefresher>,
    config: &mut AgentConfig,
) -> bool {
    if let Some(refresher) = refresher {
        let (system, breakdown) = refresher(&config.model);
        config.system = system;
        config.system_breakdown = breakdown;
        true
    } else {
        false
    }
}

async fn run_pre_compact_hooks_inner(
    hooks: &HookRunner,
    cwd: &Path,
    trusted: Option<bool>,
    session_id: Option<&str>,
    trigger: CompactionTrigger,
    custom_instructions: Option<&str>,
) -> Option<String> {
    if !hooks.has_hooks_for(HookEvent::PreCompact) {
        return None;
    }
    let input = HookInput::pre_compact(
        cwd,
        session_id.map(ToOwned::to_owned),
        Some(trigger.as_str().to_owned()),
        custom_instructions.map(ToOwned::to_owned),
    )
    .with_trusted(trusted);
    match hooks.run(&input).await {
        HookOutcome::Allow { system_message, .. } => system_message,
        HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
    }
}

fn persist_compaction(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    pre_compaction_messages: &[Message],
    persisted_prefix_len: Option<usize>,
    outcome: &mut CompactionOutcome,
    next_messages: &mut [Message],
) -> Result<(), SessionError> {
    let guard = crate::lock_unpoisoned(store);
    let already_persisted = match persisted_prefix_len {
        Some(len) => len,
        None => guard.load_active_messages(session_id)?.len(),
    };
    for message in pre_compaction_messages.iter().skip(already_persisted) {
        guard.append_message(session_id, message)?;
    }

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
