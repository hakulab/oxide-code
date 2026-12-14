//! Manual and automatic conversation compaction for [`Agent`].

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::tools::{inject_pinned_skills, preloaded_skills};
use super::{Agent, AgentConfig, AgentEvent, AgentRuntime, RunContext, SystemPromptRefresher};
use crate::compaction::{
    CompactRequest, CompactionError, CompactionOutcome, CompactionTrigger,
    MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS, attach_archive_pointer, compact_messages,
    prune_deferred_tools,
};
use crate::hooks::{HookInput, HookOutcome, HookRunner};
use crate::message::Message;
use crate::session::{SessionError, SessionStore};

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

pub(super) async fn maybe_auto_compact(
    ctx: &RunContext,
    config: &mut AgentConfig,
    messages: &mut Vec<Message>,
    loaded_skills: &mut HashSet<String>,
    active_deferred_tools: &mut BTreeMap<String, usize>,
    last_context_fill: &mut u64,
) {
    if !should_auto_compact(config, *last_context_fill) {
        return;
    }

    match run_compaction(
        &ctx.runtime,
        config,
        messages,
        CompactionTrigger::Auto,
        None,
    )
    .await
    {
        Ok((mut next_messages, mut outcome)) => {
            if let Some((store, session_id)) = &ctx.runtime.session
                && let Err(err) =
                    persist_compaction(store, session_id, &mut outcome, &mut next_messages)
            {
                tracing::warn!(error = %err, "failed to persist auto-compaction record");
            }
            *messages = next_messages;
            *loaded_skills = preloaded_skills(&ctx.runtime.skills);
            *active_deferred_tools = prune_deferred_tools(
                active_deferred_tools,
                &ctx.runtime.tools,
                MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS,
            );
            refresh_system_prompt(ctx.runtime.system_refresher.as_ref(), config);
            inject_pinned_skills(
                &ctx.runtime.skills,
                &config.pinned_skills,
                &mut config.system,
                loaded_skills,
            );
            *last_context_fill = 0;
            _ = ctx.tx.send(AgentEvent::Compacted {
                before_messages: outcome.before_messages,
                after_messages: outcome.after_messages,
                summary_chars: outcome.summary.chars().count(),
                trigger: CompactionTrigger::Auto,
            });
        }

        Err(CompactionError::NothingToCompact) => {}

        Err(err) => {
            tracing::warn!(error = %err, "auto-compaction failed, continuing without compacting");
        }
    }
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
        plugins: runtime.plugins.as_deref(),
        trigger,
        focus,
        hook_guidance: hook_guidance.as_deref(),
    };
    compact_messages(&req, messages).await
}

fn should_auto_compact(config: &AgentConfig, last_context_fill: u64) -> bool {
    config.compaction.enabled
        && config
            .context_window
            .is_some_and(|w| last_context_fill >= config.compaction.effective_threshold(w))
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
