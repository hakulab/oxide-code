//! Manual and automatic conversation compaction for [`Agent`].

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_sys::sync::lock_unpoisoned;
use tokio_util::sync::CancellationToken;

use super::{
    Agent, AgentConfig, AgentEvent, AgentRuntime, LoopState, SystemPromptRefresher, is_cancelled,
};
use crate::compaction::{
    CompactOutput, CompactRequest, CompactionError, CompactionOutcome, CompactionTrigger,
    MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS, compact_messages, find_cut_point,
    render_compaction_summary,
};
use crate::hooks::{HookEvent, HookInput, HookOutcome, HookRunner};
use crate::message::Message;
use crate::plugin::PluginManager;
use crate::retry::exponential_backoff;
use crate::session::{
    CompactionInsert, CompactionRecord, SessionError, SessionStore, with_session_store,
};

/// Output of a detached compaction run ready to be committed via [`Agent::commit_compaction`].
pub struct PreparedCompaction {
    original_messages: Vec<Message>,
    output: CompactOutput,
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
    /// Fires [`HookEvent::PreCompact`] hooks and returns any injected compaction guidance.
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
        let output = Box::pin(run_compaction(
            &self.runtime,
            &self.config,
            &self.config.pinned_skills,
            messages,
            trigger,
            focus,
        ))
        .await?;
        self.apply_and_persist_compaction(output, messages).await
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
                &config.pinned_skills,
                &messages,
                trigger,
                focus.as_deref(),
                Some(&cancel),
            ))
            .await?;
            Some(result.map(|output| PreparedCompaction {
                original_messages: messages,
                output,
            }))
        }
    }

    /// Persists and applies a [`PreparedCompaction`] produced by [`Agent::compact_detached`].
    ///
    /// Returns [`CompactionError::Session`] wrapping [`SessionError::ConcurrentWrite`] when
    /// `messages` diverged from the history snapshot `prepared` was computed from.
    pub fn commit_compaction(
        &mut self,
        prepared: PreparedCompaction,
        messages: &mut Vec<Message>,
    ) -> Result<CompactionOutcome, CompactionError> {
        self.ensure_compaction_matches_history(&prepared, messages)?;
        let mut output = prepared.output;
        if let Some((store, session_id)) = &self.runtime.session {
            persist_compaction_sync(store, session_id, messages.as_slice(), None, &mut output)?;
        }
        Ok(self.finish_compaction_state(output, messages))
    }

    /// Persists and applies a [`PreparedCompaction`] without blocking an async worker thread.
    ///
    /// Returns [`CompactionError::Session`] wrapping [`SessionError::ConcurrentWrite`] when
    /// `messages` diverged from the history snapshot `prepared` was computed from.
    pub async fn commit_compaction_async(
        &mut self,
        prepared: PreparedCompaction,
        messages: &mut Vec<Message>,
    ) -> Result<CompactionOutcome, CompactionError> {
        self.ensure_compaction_matches_history(&prepared, messages)?;
        self.apply_and_persist_compaction(prepared.output, messages)
            .await
    }

    fn ensure_compaction_matches_history(
        &self,
        prepared: &PreparedCompaction,
        messages: &[Message],
    ) -> Result<(), CompactionError> {
        if !prepared.matches_history(messages) {
            let session_id = self
                .runtime
                .session_id()
                .unwrap_or_else(|| "<ephemeral>".to_owned());
            return Err(CompactionError::Session(SessionError::ConcurrentWrite {
                session_id,
                expected_prefix_len: prepared.original_messages.len(),
                actual_len: messages.len(),
            }));
        }
        Ok(())
    }

    async fn apply_and_persist_compaction(
        &mut self,
        mut output: CompactOutput,
        messages: &mut Vec<Message>,
    ) -> Result<CompactionOutcome, CompactionError> {
        if let Some((store, session_id)) = &self.runtime.session {
            persist_compaction(store, session_id, messages.as_slice(), None, &mut output).await?;
        }

        Ok(self.finish_compaction_state(output, messages))
    }

    fn finish_compaction_state(
        &mut self,
        output: CompactOutput,
        messages: &mut Vec<Message>,
    ) -> CompactionOutcome {
        *messages = output.next_messages;
        lock_unpoisoned(&self.runtime.active_deferred_tools).prune(
            &self.runtime.tools,
            MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS,
        );
        self.reset_context_fill();
        lock_unpoisoned(&self.runtime.session_start_state).pinned_skills = None;
        _ = refresh_system_prompt(self.runtime.system_refresher.as_ref(), &mut self.config);

        output.outcome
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
            let state = lock_unpoisoned(&self.ctx.runtime.auto_compaction_state);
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

            let pinned_skills = if self.ctx.runtime.system_refresher.is_some() {
                self.config.pinned_skills.as_slice()
            } else {
                self.injected_pinned_skills.as_slice()
            };
            let Some(result) = run_compaction_cancellable(
                &self.ctx.runtime,
                &self.config,
                pinned_skills,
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
                Ok(output) => {
                    self.apply_auto_compaction(output, attempt).await;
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
                        lock_unpoisoned(&self.ctx.runtime.auto_compaction_state)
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

    async fn apply_auto_compaction(&mut self, mut output: CompactOutput, attempt: u32) {
        if let Some((store, session_id)) = &self.ctx.runtime.session {
            match persist_compaction(
                store,
                session_id,
                &self.messages,
                Some(self.persisted_prefix_len),
                &mut output,
            )
            .await
            {
                Ok(()) => self.persisted_prefix_len = output.next_messages.len(),
                Err(err) => {
                    lock_unpoisoned(&self.ctx.runtime.auto_compaction_state)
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
        self.messages = output.next_messages;
        lock_unpoisoned(&self.ctx.runtime.active_deferred_tools).prune(
            &self.ctx.runtime.tools,
            MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS,
        );
        let refreshed =
            refresh_system_prompt(self.ctx.runtime.system_refresher.as_ref(), &mut self.config);
        lock_unpoisoned(&self.ctx.runtime.session_start_state).pinned_skills = None;
        self.sync_system_and_loaded_skills(refreshed);
        {
            let mut state = lock_unpoisoned(&self.ctx.runtime.auto_compaction_state);
            state.last_context_fill = 0;
            state.guard.record_compacted();
        }
        _ = self.ctx.tx.send(AgentEvent::Compacted {
            before_messages: output.outcome.before_messages,
            after_messages: output.outcome.after_messages,
            summary_chars: output.outcome.summary.chars().count(),
            trigger: CompactionTrigger::Auto,
            messages: self.messages.clone(),
        });
    }
}

async fn run_compaction_cancellable(
    runtime: &AgentRuntime,
    config: &AgentConfig,
    pinned_skills: &[String],
    messages: &[Message],
    trigger: CompactionTrigger,
    focus: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> Option<Result<CompactOutput, CompactionError>> {
    tokio::select! {
        biased;
        () = crate::cancelled_or_pending(cancel) => None,
        result = run_compaction(
            runtime,
            config,
            pinned_skills,
            messages,
            trigger,
            focus,
        ) => Some(result),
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
    pinned_skills: &[String],
    messages: &[Message],
    trigger: CompactionTrigger,
    focus: Option<&str>,
) -> Result<CompactOutput, CompactionError> {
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
        session_id: session_id.as_deref(),
        config: &config.compaction,
        skills: &runtime.skills,
        pinned_skills,
        plugins: runtime.plugins.as_deref(),
        trigger,
        focus,
        hook_guidance: hook_guidance.as_deref(),
    };
    let prior = messages.first().and_then(Message::compaction_metadata);
    compact_messages(&req, messages, prior).await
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

async fn persist_compaction(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    pre_compaction_messages: &[Message],
    persisted_prefix_len: Option<usize>,
    output: &mut CompactOutput,
) -> Result<(), SessionError> {
    let owned_session_id = session_id.to_owned();
    let owned_messages = pre_compaction_messages.to_vec();
    let compacted_prefix_len = output.outcome.compacted_prefix_len;
    let summary = output.outcome.metadata.summary.clone();
    let trigger = output.outcome.trigger.as_str();
    let active_skills = output.outcome.active_skills.clone();
    let active_skills_block = output.outcome.metadata.active_skills_block.clone();
    let subagent_outputs = output.outcome.metadata.subagent_outputs.clone();
    let modified_files = output.outcome.metadata.modified_files.clone();
    let read_files = output.outcome.metadata.read_files.clone();

    let Some(record) = with_session_store(store, move |guard| {
        guard.persist_compaction(
            &owned_session_id,
            &owned_messages,
            persisted_prefix_len,
            compacted_prefix_len,
            &CompactionInsert {
                summary: &summary,
                trigger,
                active_skills: &active_skills,
                active_skills_block: active_skills_block.as_deref(),
                archived_seq_range: None,
                subagent_outputs: &subagent_outputs,
                modified_files: &modified_files,
                read_files: &read_files,
            },
        )
    })
    .await?
    else {
        return Ok(());
    };

    apply_persisted_compaction_record(session_id, &record, output);
    Ok(())
}

fn persist_compaction_sync(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    pre_compaction_messages: &[Message],
    persisted_prefix_len: Option<usize>,
    output: &mut CompactOutput,
) -> Result<(), SessionError> {
    let guard = lock_unpoisoned(store);
    let Some(record) = guard.persist_compaction(
        session_id,
        pre_compaction_messages,
        persisted_prefix_len,
        output.outcome.compacted_prefix_len,
        &CompactionInsert {
            summary: &output.outcome.metadata.summary,
            trigger: output.outcome.trigger.as_str(),
            active_skills: &output.outcome.active_skills,
            active_skills_block: output.outcome.metadata.active_skills_block.as_deref(),
            archived_seq_range: None,
            subagent_outputs: &output.outcome.metadata.subagent_outputs,
            modified_files: &output.outcome.metadata.modified_files,
            read_files: &output.outcome.metadata.read_files,
        },
    )?
    else {
        return Ok(());
    };

    apply_persisted_compaction_record(session_id, &record, output);
    Ok(())
}

fn apply_persisted_compaction_record(
    session_id: &str,
    record: &CompactionRecord,
    output: &mut CompactOutput,
) {
    output.outcome.metadata.archived_session_id = Some(session_id.to_owned());
    output.outcome.metadata.archived_seq_range =
        record.archived_start_seq.zip(record.archived_end_seq);

    let rendered = render_compaction_summary(&output.outcome.metadata);
    output.outcome.summary.clone_from(&rendered);
    if let Some(first) = output.next_messages.first_mut() {
        *first = Message::user(rendered)
            .with_loaded_skills(output.outcome.active_skills.clone())
            .with_compaction(output.outcome.metadata.clone());
    }
}
