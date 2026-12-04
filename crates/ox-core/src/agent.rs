//! Multi-turn streaming agent loop coordinating a [`Wire`] and [`ToolRegistry`].

mod steering;
mod tools;

pub(crate) use tools::extract_file_path;
mod turn;

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_util::Stream;
use serde_json::Value;
use tokio::sync::mpsc;
pub use tokio_util::sync::CancellationToken;

use steering::inject_steering;
pub use steering::{SteeringMode, SteeringReceiver, SteeringSender, steering_channel};
use tools::{execute_tools, inject_always_active_skills};
use turn::run_turn;

use crate::attachments::AttachmentResolver;
use crate::client::{ReasoningEffort, Request, StopReason, Usage, Wire};
use crate::compaction::{
    CompactRequest, CompactionError, CompactionOutcome, CompactionTrigger, compact_messages,
};
use crate::config::CompactionConfig;
use crate::hooks::{HookInput, HookOutcome, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message, Role};
use crate::plugin::PluginManager;
use crate::session::{SessionError, SessionStore, is_user_turn};
use crate::skills::SkillRegistry;
use crate::tools::{ToolContext, ToolRegistry};

/// Default maximum number of model turns before an [`Agent`] stops.
pub const DEFAULT_MAX_TURNS: usize = 32;

/// Configuration for a multi-turn [`Agent`] run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// Wire model identifier passed in each completion request.
    pub model: String,
    /// Optional system instruction sent with each turn.
    pub system: Option<String>,
    /// Optional maximum output tokens per turn.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level per turn.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Maximum number of model turns before stopping.
    pub max_turns: usize,
    /// Optional model context window in tokens used to compute the auto-compaction threshold.
    pub context_window: Option<u64>,
    /// Conversation compaction settings.
    pub compaction: CompactionConfig,
}

impl AgentConfig {
    /// Creates an [`AgentConfig`] for `model` with [`DEFAULT_MAX_TURNS`].
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: None,
            max_output_tokens: None,
            reasoning_effort: None,
            max_turns: DEFAULT_MAX_TURNS,
            context_window: None,
            compaction: CompactionConfig::default(),
        }
    }
}

/// Reason the agent loop terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStopReason {
    /// Model finished without requesting further tool calls.
    Completed(StopReason),
    /// Reached [`AgentConfig::max_turns`] while tool calls were still pending.
    MaxTurnsReached,
}

/// Incremental event emitted while an [`Agent`] executes a multi-turn run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Incremental plain text output from the model.
    TextDelta(String),
    /// Incremental reasoning / thinking text from the model.
    ThinkingDelta(String),
    /// A tool call is about to be executed.
    ToolCallStart {
        /// Call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// JSON arguments passed to the tool.
        arguments: Value,
    },
    /// A tool call finished executing.
    ToolResult {
        /// Call identifier matching [`AgentEvent::ToolCallStart::id`].
        call_id: String,
        /// Tool name.
        name: String,
        /// Textual output returned to the model.
        content: String,
        /// Whether the tool execution failed.
        is_error: bool,
    },
    /// Token usage reported for a turn.
    TurnUsage(Usage),
    /// A mid-stream steering message was injected into the conversation.
    SteeringInjected {
        /// Text content of the injected steering message.
        content: String,
        /// Delivery mode used to inject the steering message.
        mode: SteeringMode,
    },
    /// Conversation history was compacted.
    Compacted {
        /// Number of messages before compaction.
        before_messages: usize,
        /// Number of messages after compaction (including the summary message).
        after_messages: usize,
        /// Character length of the generated summary message.
        summary_chars: usize,
        /// Trigger that initiated compaction.
        trigger: CompactionTrigger,
    },
    /// Agent loop finished cleanly.
    Done {
        /// Why the loop stopped.
        reason: AgentStopReason,
        /// Total number of model turns executed.
        turns: usize,
        /// Full conversation history including assistant and tool-result messages.
        messages: Vec<Message>,
    },
    /// Unrecoverable error from the wire or stream.
    Error(String),
}

/// Boxed stream of [`AgentEvent`] items produced by [`Agent::run`].
pub type AgentEventStream = Pin<Box<dyn Stream<Item = AgentEvent> + Send>>;

/// Fallback permission handler consulted when [`HookEvent::PermissionRequest`] hooks ask for
/// approval or render no decision.
///
/// [`HookEvent::PermissionRequest`]: crate::hooks::HookEvent::PermissionRequest
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// Decides whether `tool_name` with `arguments` may execute.
    async fn check(
        &self,
        tool_name: &str,
        arguments: &Value,
        reason: Option<&str>,
    ) -> PermissionDecision;
}

/// Callback invoked after compaction to rebuild the base system prompt.
pub type SystemPromptRefresher = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Multi-turn streaming agent that coordinates a [`Wire`] and a [`ToolRegistry`].
pub struct Agent {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    config: AgentConfig,
    hooks: HookRunner,
    skills: Arc<SkillRegistry>,
    plugins: Option<Arc<PluginManager>>,
    system_refresher: Option<SystemPromptRefresher>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    history: Vec<Message>,
    session: Option<(Arc<Mutex<SessionStore>>, String)>,
}

impl Agent {
    /// Creates a new [`Agent`] with the given wire, tool registry, tool context, and config.
    pub fn new(
        wire: Arc<dyn Wire>,
        tools: Arc<ToolRegistry>,
        tool_ctx: ToolContext,
        config: AgentConfig,
    ) -> Self {
        Self {
            wire,
            tools,
            tool_ctx,
            config,
            hooks: HookRunner::default(),
            skills: Arc::new(SkillRegistry::new()),
            plugins: None,
            system_refresher: None,
            permission_handler: None,
            attachment_resolver: None,
            history: Vec::new(),
            session: None,
        }
    }

    /// Attaches a [`HookRunner`] to fire lifecycle hooks during [`Agent::run`].
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
        self
    }

    /// Attaches a [`SkillRegistry`] for automatic session-start and matcher-driven skill loading.
    #[must_use]
    pub fn with_skills(mut self, skills: Arc<SkillRegistry>) -> Self {
        self.skills = skills;
        self
    }

    /// Attaches a [`PluginManager`] for optional plugin-backed compaction (`compaction/compact`).
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginManager>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Attaches a callback invoked after compaction to refresh [`AgentConfig::system`].
    #[must_use]
    pub fn with_system_refresher(mut self, refresher: SystemPromptRefresher) -> Self {
        self.system_refresher = Some(refresher);
        self
    }

    /// Attaches a fallback [`PermissionHandler`] consulted after `PermissionRequest` hooks.
    #[must_use]
    pub fn with_permission_handler(mut self, handler: Arc<dyn PermissionHandler>) -> Self {
        self.permission_handler = Some(handler);
        self
    }

    /// Attaches an [`AttachmentResolver`] to resolve message attachments before sending requests to
    /// the provider wire.
    #[must_use]
    pub fn with_attachment_resolver(mut self, resolver: Arc<AttachmentResolver>) -> Self {
        self.attachment_resolver = Some(resolver);
        self
    }

    /// Attaches a persistent [`SessionStore`] and session identifier for steering persistence and
    /// rewind operations.
    #[must_use]
    pub fn with_session(
        mut self,
        store: Arc<Mutex<SessionStore>>,
        session_id: impl Into<String>,
    ) -> Self {
        self.session = Some((store, session_id.into()));
        self
    }

    /// Sets the in-memory conversation history owned by this [`Agent`].
    #[must_use]
    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.history = history;
        self
    }

    /// Returns the in-memory conversation history owned by this [`Agent`].
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    /// Returns a mutable reference to the in-memory conversation history owned by this [`Agent`].
    pub fn history_mut(&mut self) -> &mut Vec<Message> {
        &mut self.history
    }

    /// Replaces the in-memory conversation history owned by this [`Agent`].
    pub fn set_history(&mut self, history: Vec<Message>) {
        self.history = history;
    }

    /// Appends `message` to the attached [`SessionStore`], or succeeds as a no-op when no session
    /// is attached.
    pub fn append_session_message(&self, message: &Message) -> Result<(), SessionError> {
        if let Some((store, session_id)) = &self.session {
            crate::lock_unpoisoned(store).append_message(session_id, message)?;
        }
        Ok(())
    }

    /// Rewinds the conversation to the zero-based `user_turn_index`. When a [`SessionStore`] is
    /// attached, SQLite is rewound and [`Agent::history`] is reloaded from the active session view
    /// so post-compaction rewinds stay in sync and a storage failure leaves [`Agent::history`]
    /// unchanged. Returns the number of removed messages.
    pub fn rewind_to_user_message(
        &mut self,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_message_inner(user_turn_index, false)
    }

    /// Forks the attached session into a new session and switches the active session ID to the
    /// fork.
    ///
    /// When `user_turn_index` is `Some(idx)`, the fork includes messages up to and including that
    /// zero-based human user turn. Reloads [`Agent::history`] from SQLite's active view of the
    /// forked session so post-compaction forks stay in sync. Returns `Ok(None)` when no
    /// [`SessionStore`] is attached.
    pub fn fork_session(
        &mut self,
        user_turn_index: Option<usize>,
    ) -> Result<Option<String>, SessionError> {
        let Some((store, session_id)) = &self.session else {
            return Ok(None);
        };

        let (new_id, active_messages) = {
            let guard = crate::lock_unpoisoned(store);
            let new_id = match user_turn_index {
                Some(idx) => guard.fork_session_at_user_turn(session_id, idx)?,
                None => guard.fork_session(session_id, None)?,
            };
            let active_messages = guard.load_active_messages(&new_id)?;
            (new_id, active_messages)
        };

        self.history = active_messages;
        self.session = Some((Arc::clone(store), new_id.clone()));
        Ok(Some(new_id))
    }

    /// Rewinds the conversation to before the zero-based `user_turn_index`, deleting that user
    /// turn and all subsequent messages. When a [`SessionStore`] is attached, SQLite is rewound
    /// and [`Agent::history`] is reloaded from the active session view so post-compaction rewinds
    /// stay in sync and a storage failure leaves [`Agent::history`] unchanged. Returns the number
    /// of removed messages.
    pub fn rewind_before_user_message(
        &mut self,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_message_inner(user_turn_index, true)
    }

    fn rewind_user_message_inner(
        &mut self,
        user_turn_index: usize,
        delete_target: bool,
    ) -> Result<usize, SessionError> {
        if let Some((store, session_id)) = &self.session {
            let guard = crate::lock_unpoisoned(store);
            let deleted = if delete_target {
                guard.rewind_before_user_turn(session_id, user_turn_index)?
            } else {
                guard.rewind_to_user_turn(session_id, user_turn_index)?
            };
            self.history = guard.load_active_messages(session_id)?;
            return Ok(deleted);
        }

        let user_turn_indices: Vec<usize> = self
            .history
            .iter()
            .enumerate()
            .filter_map(|(idx, message)| is_user_turn(message).then_some(idx))
            .collect();

        let Some(&target_idx) = user_turn_indices.get(user_turn_index) else {
            return Err(SessionError::InvalidRewindTarget {
                session_id: String::new(),
                user_turn_index,
                available_turns: user_turn_indices.len(),
            });
        };

        let keep_len = if delete_target {
            target_idx
        } else {
            target_idx + 1
        };
        let removed = self.history.len() - keep_len;
        self.history.truncate(keep_len);
        Ok(removed)
    }

    /// Fires [`HookEvent::PreCompact`](crate::hooks::HookEvent::PreCompact) hooks and returns any
    /// injected compaction guidance.
    pub async fn run_pre_compact_hooks(
        &self,
        trigger: CompactionTrigger,
        custom_instructions: Option<&str>,
    ) -> Option<String> {
        run_pre_compact_hooks_inner(
            &self.hooks,
            &self.tool_ctx.cwd,
            self.session.as_ref().map(|(_, id)| id.as_str()),
            trigger,
            custom_instructions,
        )
        .await
    }

    /// Compacts [`Agent::history`] in place, persisting a non-destructive compaction record when a
    /// [`SessionStore`] is attached and refreshing [`AgentConfig::system`] when a
    /// [`SystemPromptRefresher`] is configured.
    pub async fn compact(
        &mut self,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome, CompactionError> {
        let hook_guidance = self.run_pre_compact_hooks(trigger, focus).await;
        let req = CompactRequest {
            wire: &*self.wire,
            model: &self.config.model,
            cwd: &self.tool_ctx.cwd,
            config: &self.config.compaction,
            skills: &self.skills,
            plugins: self.plugins.as_deref(),
            trigger,
            focus,
            hook_guidance: hook_guidance.as_deref(),
        };
        let (next_messages, outcome) = compact_messages(&req, &self.history).await?;

        if let Some((store, session_id)) = &self.session {
            persist_compaction(store, session_id, &outcome)?;
        }

        self.history = next_messages;
        if let Some(refresher) = &self.system_refresher {
            self.config.system = refresher();
        }

        Ok(outcome)
    }

    /// Starts the multi-turn agent loop with `messages` and returns a stream of [`AgentEvent`]s.
    pub fn run(&self, messages: Vec<Message>) -> AgentEventStream {
        self.run_internal(messages, None, None)
    }

    /// Starts the multi-turn agent loop with `messages` and a mid-stream [`SteeringReceiver`],
    /// returning a stream of [`AgentEvent`]s.
    pub fn run_with_steering(
        &self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
    ) -> AgentEventStream {
        self.run_internal(messages, Some(steering), None)
    }

    /// Starts the multi-turn agent loop with `messages` and an external [`CancellationToken`],
    /// returning a stream of [`AgentEvent`]s.
    pub fn run_with_cancel(
        &self,
        messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> AgentEventStream {
        self.run_internal(messages, None, Some(cancel))
    }

    fn run_internal(
        &self,
        messages: Vec<Message>,
        steering: Option<SteeringReceiver>,
        external_cancel: Option<CancellationToken>,
    ) -> AgentEventStream {
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = RunContext {
            wire: Arc::clone(&self.wire),
            tools: Arc::clone(&self.tools),
            tool_ctx: self.tool_ctx.clone(),
            hooks: self.hooks.clone(),
            skills: Arc::clone(&self.skills),
            plugins: self.plugins.clone(),
            system_refresher: self.system_refresher.clone(),
            permission_handler: self.permission_handler.clone(),
            attachment_resolver: self.attachment_resolver.clone(),
            session: self.session.clone(),
            tx,
        };
        let config = self.config.clone();

        tokio::spawn(async move {
            run_loop(ctx, config, messages, steering, external_cancel).await;
        });

        Box::pin(ReceiverStream(rx))
    }
}

struct RunContext {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    hooks: HookRunner,
    skills: Arc<SkillRegistry>,
    plugins: Option<Arc<PluginManager>>,
    system_refresher: Option<SystemPromptRefresher>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    session: Option<(Arc<Mutex<SessionStore>>, String)>,
    tx: mpsc::UnboundedSender<AgentEvent>,
}

struct ReceiverStream(mpsc::UnboundedReceiver<AgentEvent>);

impl Stream for ReceiverStream {
    type Item = AgentEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

async fn run_loop(
    ctx: RunContext,
    mut config: AgentConfig,
    mut messages: Vec<Message>,
    mut steering: Option<SteeringReceiver>,
    external_cancel: Option<CancellationToken>,
) {
    let specs = ctx.tools.specs();
    let mut turns = 0;
    let mut loaded_skills = HashSet::new();
    let mut last_context_fill: u64 = 0;

    inject_always_active_skills(&ctx.skills, &mut config.system, &mut loaded_skills);

    if !run_session_start_hooks(&ctx, &mut config, &mut messages).await {
        return;
    }

    while turns < config.max_turns {
        maybe_auto_compact(
            &ctx,
            &mut config,
            &mut messages,
            &mut loaded_skills,
            &mut last_context_fill,
        )
        .await;

        turns += 1;

        let Some(wire_messages) = resolve_wire_messages(&ctx, &messages).await else {
            run_session_end_hook(&ctx).await;
            return;
        };

        let req = build_turn_request(&config, wire_messages, specs.clone());

        let cancel = external_cancel
            .clone()
            .or_else(|| steering.as_ref().map(SteeringReceiver::active_token));

        let Some(turn) = run_turn(&*ctx.wire, req, &ctx.tx, cancel.as_ref()).await else {
            run_session_end_hook(&ctx).await;
            return;
        };

        if is_cancelled(external_cancel.as_ref()) {
            run_session_end_hook(&ctx).await;
            return;
        }

        if let Some(usage) = turn.usage {
            last_context_fill = usage.context_fill();
        }

        if !turn.assistant_blocks.is_empty() {
            messages.push(Message {
                role: Role::Assistant,
                content: turn.assistant_blocks,
            });
        }

        if !ctx.hooks.is_empty() {
            _ = ctx
                .hooks
                .run(&HookInput::turn_end(&ctx.tool_ctx.cwd, turns))
                .await;
        }

        if turn.tool_calls.is_empty() {
            if turns < config.max_turns {
                match inject_steering(&ctx, &mut steering, &mut messages) {
                    Ok(injected) if injected > 0 => continue,
                    Ok(_) => {}

                    Err(()) => {
                        run_session_end_hook(&ctx).await;
                        return;
                    }
                }
            }
            finish_run_hooks(&ctx).await;
            _ = ctx.tx.send(AgentEvent::Done {
                reason: AgentStopReason::Completed(turn.stop_reason),
                turns,
                messages,
            });
            return;
        }

        let Some(tool_results) =
            execute_tools(&ctx, &mut loaded_skills, turn.tool_calls, cancel.as_ref()).await
        else {
            run_session_end_hook(&ctx).await;
            return;
        };

        if is_cancelled(external_cancel.as_ref()) {
            run_session_end_hook(&ctx).await;
            return;
        }

        messages.push(Message {
            role: Role::User,
            content: tool_results,
        });

        if turns < config.max_turns && inject_steering(&ctx, &mut steering, &mut messages).is_err()
        {
            run_session_end_hook(&ctx).await;
            return;
        }
    }

    finish_run_hooks(&ctx).await;
    _ = ctx.tx.send(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns,
        messages,
    });
}

fn is_cancelled(token: Option<&CancellationToken>) -> bool {
    token.is_some_and(CancellationToken::is_cancelled)
}

fn build_turn_request(
    config: &AgentConfig,
    messages: Vec<Message>,
    tools: Vec<crate::message::ToolSpec>,
) -> Request {
    Request {
        model: config.model.clone(),
        system: config.system.clone(),
        messages,
        tools,
        max_output_tokens: config.max_output_tokens,
        reasoning_effort: config.reasoning_effort,
    }
}

async fn maybe_auto_compact(
    ctx: &RunContext,
    config: &mut AgentConfig,
    messages: &mut Vec<Message>,
    loaded_skills: &mut HashSet<String>,
    last_context_fill: &mut u64,
) {
    let should_compact = config.compaction.enabled
        && config
            .context_window
            .is_some_and(|w| *last_context_fill >= config.compaction.effective_threshold(w));
    if !should_compact {
        return;
    }
    let hook_guidance = run_pre_compact_hooks_inner(
        &ctx.hooks,
        &ctx.tool_ctx.cwd,
        ctx.session.as_ref().map(|(_, id)| id.as_str()),
        CompactionTrigger::Auto,
        None,
    )
    .await;

    let req = CompactRequest {
        wire: &*ctx.wire,
        model: &config.model,
        cwd: &ctx.tool_ctx.cwd,
        config: &config.compaction,
        skills: &ctx.skills,
        plugins: ctx.plugins.as_deref(),
        trigger: CompactionTrigger::Auto,
        focus: None,
        hook_guidance: hook_guidance.as_deref(),
    };

    match compact_messages(&req, messages).await {
        Ok((next_messages, outcome)) => {
            if let Some((store, session_id)) = &ctx.session
                && let Err(err) = persist_compaction(store, session_id, &outcome)
            {
                tracing::warn!(error = %err, "failed to persist auto-compaction record");
            }
            *messages = next_messages;
            loaded_skills.clear();
            if let Some(refresher) = &ctx.system_refresher {
                config.system = refresher();
            }
            inject_always_active_skills(&ctx.skills, &mut config.system, loaded_skills);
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

async fn run_pre_compact_hooks_inner(
    hooks: &HookRunner,
    cwd: &std::path::Path,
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
    outcome: &CompactionOutcome,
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

    _ = guard.record_compaction(
        session_id,
        up_to_seq,
        &outcome.summary,
        outcome.trigger.as_str(),
    )?;
    Ok(())
}

async fn resolve_wire_messages(ctx: &RunContext, messages: &[Message]) -> Option<Vec<Message>> {
    let Some(resolver) = &ctx.attachment_resolver else {
        return Some(messages.to_vec());
    };
    match resolver.resolve_messages(messages).await {
        Ok(wire_messages) => Some(wire_messages),
        Err(err) => {
            _ = ctx.tx.send(AgentEvent::Error(err.to_string()));
            None
        }
    }
}

async fn run_session_end_hook(ctx: &RunContext) {
    if !ctx.hooks.is_empty() {
        _ = ctx
            .hooks
            .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
            .await;
    }
}

async fn finish_run_hooks(ctx: &RunContext) {
    if !ctx.hooks.is_empty() {
        _ = ctx.hooks.run(&HookInput::stop(&ctx.tool_ctx.cwd)).await;
        _ = ctx
            .hooks
            .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
            .await;
    }
}

async fn run_session_start_hooks(
    ctx: &RunContext,
    config: &mut AgentConfig,
    messages: &mut [Message],
) -> bool {
    if ctx.hooks.is_empty() {
        return true;
    }

    if let HookOutcome::Allow {
        system_message: Some(msg),
        ..
    } = ctx
        .hooks
        .run(&HookInput::session_start(&ctx.tool_ctx.cwd))
        .await
    {
        append_system_context(&mut config.system, &msg);
    }

    if let Some(prompt) = last_user_prompt(messages) {
        match ctx
            .hooks
            .run(&HookInput::user_prompt_submit(&ctx.tool_ctx.cwd, prompt))
            .await
        {
            HookOutcome::Block { reason } => {
                _ = ctx
                    .hooks
                    .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
                    .await;
                _ = ctx
                    .tx
                    .send(AgentEvent::Error(format!("Blocked by hook: {reason}")));
                return false;
            }

            HookOutcome::Allow {
                system_message: Some(msg),
                ..
            } => {
                if let Some(user_msg) = messages.iter_mut().rev().find(|m| m.role == Role::User) {
                    user_msg.content.push(ContentBlock::Text { text: msg });
                }
            }

            HookOutcome::Allow {
                system_message: None,
                ..
            }
            | HookOutcome::Error { .. } => {}
        }
    }

    true
}

fn append_system_context(system: &mut Option<String>, ctx: &str) {
    match system {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(ctx);
        }

        _ => *system = Some(ctx.to_owned()),
    }
}

fn last_user_prompt(messages: &[Message]) -> Option<String> {
    let user_msg = messages.iter().rev().find(|m| m.role == Role::User)?;
    let parts: Vec<&str> = user_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures_util::StreamExt as _;
    use serde_json::{Value, json};
    use tempfile::tempdir;

    use super::{
        Agent, AgentConfig, AgentEvent, AgentStopReason, PermissionHandler, SteeringMode,
        steering_channel,
    };
    use crate::client::{ClientError, ReasoningEffort, ResponseEvent, StopReason, Usage, Wire};
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use crate::message::{ContentBlock, Message, Role};
    use crate::session::{SessionError, SessionStore};
    use crate::test_support::ScriptedWire;
    use crate::tools::{ToolContext, ToolRegistry};

    #[tokio::test]
    async fn single_turn_text_and_thinking() {
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::ReasoningDelta {
                text: "plan".into(),
                signature: Some("sig-1".into()),
            }),
            Ok(ResponseEvent::TextDelta("Hello ".into())),
            Ok(ResponseEvent::TextDelta("world".into())),
            Ok(ResponseEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 2,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            })),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));

        let dir = tempdir().expect("create tempdir");
        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;

        assert_eq!(events[0], AgentEvent::ThinkingDelta("plan".into()));
        assert_eq!(events[1], AgentEvent::TextDelta("Hello ".into()));
        assert_eq!(events[2], AgentEvent::TextDelta("world".into()));
        assert_eq!(
            events[3],
            AgentEvent::TurnUsage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 2,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            })
        );

        match &events[4] {
            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
                assert_eq!(*turns, 1);
                assert_eq!(messages.len(), 2);
                assert_eq!(messages[1].role, Role::Assistant);
                assert_eq!(
                    messages[1].content,
                    vec![
                        ContentBlock::Reasoning {
                            text: "plan".into(),
                            signature: Some("sig-1".into()),
                        },
                        ContentBlock::Text {
                            text: "Hello world".into(),
                        },
                    ]
                );
            }

            other => panic!("expected Done event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn multi_turn_tool_call_roundtrip() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "note.txt", "content": "hello\n" }),
                    thought_signature: Some("sig-call-1".into()),
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Wrote note.txt.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("write a file")])
            .collect()
            .await;

        assert!(matches!(
            &events[0],
            AgentEvent::ToolCallStart { id, name, .. } if id == "call_1" && name == "write"
        ));
        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { call_id, name, is_error, .. }
                if call_id == "call_1" && name == "write" && !is_error
        ));
        assert_eq!(events[2], AgentEvent::TextDelta("Wrote note.txt.".into()));

        match &events[3] {
            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
                assert_eq!(*turns, 2);
                assert_eq!(messages.len(), 4);
                assert_eq!(messages[2].role, Role::User);
                assert!(matches!(
                    &messages[2].content[0],
                    ContentBlock::ToolResult { call_id, is_error, .. }
                        if call_id == "call_1" && !is_error
                ));
            }

            other => panic!("expected Done event, got {other:?}"),
        }

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].messages.len(), 1);
        assert_eq!(requests[1].messages.len(), 3);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).expect("read written file"),
            "hello\n"
        );
    }

    #[tokio::test]
    async fn preserves_redacted_reasoning_thought_signature_and_effort() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::RedactedReasoning("opaque-blob".into())),
                Ok(ResponseEvent::ToolCall {
                    id: "call_sig".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "sig.txt", "content": "ok\n" }),
                    thought_signature: Some("sig-call-1".into()),
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let mut cfg = AgentConfig::new("mock-model");
        cfg.reasoning_effort = Some(ReasoningEffort::High);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            cfg,
        );

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("go")]).collect().await;
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(requests[1].reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(
            requests[1].messages[1].content,
            vec![
                ContentBlock::RedactedReasoning {
                    data: "opaque-blob".into(),
                },
                ContentBlock::ToolCall {
                    id: "call_sig".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "sig.txt", "content": "ok\n" }),
                    thought_signature: Some("sig-call-1".into()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn tool_error_is_returned_to_model_without_crashing() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_missing".into(),
                    name: "nonexistent".into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Recovered.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("try unknown tool")])
            .collect()
            .await;

        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { call_id, is_error, content, .. }
                if call_id == "call_missing" && *is_error && content.contains("tool not found")
        ));
        assert_eq!(events[2], AgentEvent::TextDelta("Recovered.".into()));
        assert!(matches!(
            &events[3],
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn stops_when_max_turns_reached() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "nonexistent".into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_2".into(),
                    name: "nonexistent".into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
        ]));

        let mut cfg = AgentConfig::new("mock-model");
        cfg.max_turns = 2;

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            cfg,
        );

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("loop")]).collect().await;

        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 2,
                ..
            })
        ));
        assert_eq!(wire.recorded_requests().len(), 2);
    }

    #[tokio::test]
    async fn emits_error_on_wire_or_stream_failure() {
        let dir = tempdir().expect("create tempdir");

        let connect_wire = Arc::new(ScriptedWire::new(vec![Err(ClientError::StreamParse(
            "connect failed".into(),
        ))]));
        let agent = Agent::new(
            connect_wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );
        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
        assert_eq!(
            events,
            vec![AgentEvent::Error(
                "stream parse error: connect failed".into()
            )]
        );

        let midstream_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("partial".into())),
            Err(ClientError::StreamParse("truncated".into())),
        ])]));
        let agent = Agent::new(
            midstream_wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );
        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
        assert_eq!(
            events,
            vec![
                AgentEvent::TextDelta("partial".into()),
                AgentEvent::Error("stream parse error: truncated".into()),
            ]
        );
    }

    #[tokio::test]
    async fn empty_stream_completes_without_appending_empty_assistant_message() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![Ok(Vec::new())]));
        let agent = Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
        match &events[0] {
            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
                assert_eq!(*turns, 1);
                assert_eq!(messages.len(), 1);
            }

            other => panic!("expected Done event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn zero_max_turns_and_signature_only_reasoning() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(Vec::new()));
        let mut cfg = AgentConfig::new("mock-model");
        cfg.max_turns = 0;

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            cfg,
        );
        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
        assert!(matches!(
            &events[0],
            AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 0,
                ..
            }
        ));
        assert_eq!(wire.recorded_requests(), []);

        let sig_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-only".into()),
            }),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));
        let agent = Agent::new(
            sig_wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        );
        let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::Done { messages, .. } => {
                assert_eq!(
                    messages[1].content,
                    vec![ContentBlock::Reasoning {
                        text: String::new(),
                        signature: Some("sig-only".into()),
                    }]
                );
            }

            other => panic!("expected Done event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pre_tool_use_hook_blocks_tool_and_stop_hook_fires() {
        let dir = tempdir().expect("create tempdir");
        let stop_marker = dir.path().join("stop.txt");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_blocked".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "forbidden.txt", "content": "nope\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Understood.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PreToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'writes disabled\\n' >&2; exit 2".into(),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::Stop,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("printf 'stopped' > '{}'", stop_marker.display()),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gemini-4-hydrogen"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;

        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { call_id, is_error, content, .. }
                if call_id == "call_blocked"
                    && *is_error
                    && content == "Blocked by hook: writes disabled"
        ));
        assert!(!dir.path().join("forbidden.txt").exists());
        assert_eq!(
            std::fs::read_to_string(&stop_marker).expect("read stop marker"),
            "stopped"
        );
    }

    #[tokio::test]
    async fn pre_tool_use_updates_input_and_post_tool_use_fires() {
        let dir = tempdir().expect("create tempdir");
        let post_marker = dir.path().join("post.txt");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_rewrite".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "orig.txt", "content": "orig\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PreToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    r#"printf '%s' '{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}'"#.into(),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PostToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("cat > '{}'", post_marker.display()),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gpt-6.2"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));
        assert!(!dir.path().join("orig.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rewritten.txt")).expect("read rewritten"),
            "updated\n"
        );
        let post_payload = std::fs::read_to_string(&post_marker).expect("read post payload");
        assert!(post_payload.contains("PostToolUse"));
        assert!(post_payload.contains("rewritten.txt"));
    }

    fn sh_hook(event: HookEvent, matcher: Option<&str>, script: impl Into<String>) -> HookConfig {
        HookConfig {
            event,
            matcher: matcher.map(str::to_owned),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }
    }

    #[tokio::test]
    async fn lifecycle_hooks_fire_and_inject_context() {
        let dir = tempdir().expect("create tempdir");
        let log_file = dir.path().join("events.log");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_ctx".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "note.txt", "content": "hi\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("All set.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            sh_hook(
                HookEvent::SessionStart,
                None,
                format!(
                    r#"echo SessionStart >> '{}'; printf '%s' '{{"systemMessage":"session-ctx"}}'"#,
                    log_file.display()
                ),
            ),
            sh_hook(
                HookEvent::UserPromptSubmit,
                None,
                format!(
                    r#"echo UserPromptSubmit >> '{}'; printf '%s' '{{"hookSpecificOutput":{{"additionalContext":"prompt-ctx"}}}}'"#,
                    log_file.display()
                ),
            ),
            sh_hook(
                HookEvent::PreToolUse,
                Some("wri*"),
                r#"printf '%s' '{"systemMessage":"pre-ctx"}'"#,
            ),
            sh_hook(
                HookEvent::PostToolUse,
                Some("wri*"),
                r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"post-ctx"}}'"#,
            ),
            sh_hook(
                HookEvent::TurnEnd,
                None,
                format!("echo TurnEnd >> '{}'", log_file.display()),
            ),
            sh_hook(
                HookEvent::SessionEnd,
                None,
                format!("echo SessionEnd >> '{}'", log_file.display()),
            ),
        ]);

        let mut cfg = AgentConfig::new("claude-sonnet-5-5");
        cfg.system = Some("base-system".into());
        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write note")]).collect().await;

        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { content, is_error, .. }
                if !*is_error && content.contains("pre-ctx") && content.contains("post-ctx")
        ));

        let recorded = wire.recorded_requests();
        assert_eq!(
            recorded[0].system.as_deref(),
            Some("base-system\n\nsession-ctx")
        );
        assert!(recorded[0].messages[0].content.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text == "prompt-ctx"
        )));

        let log = std::fs::read_to_string(&log_file).expect("read lifecycle log");
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            vec![
                "SessionStart",
                "UserPromptSubmit",
                "TurnEnd",
                "TurnEnd",
                "SessionEnd"
            ]
        );
    }

    #[tokio::test]
    async fn user_prompt_submit_blocks_run_and_fires_session_end() {
        let dir = tempdir().expect("create tempdir");
        let end_marker = dir.path().join("ended.txt");
        let wire = Arc::new(ScriptedWire::new(Vec::new()));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::UserPromptSubmit,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'disallowed prompt\\n' >&2; exit 1".into(),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::Block,
            },
            HookConfig {
                event: HookEvent::SessionEnd,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("printf 'ended' > '{}'", end_marker.display()),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gemini-4-hydrogen"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("secret")]).collect().await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            AgentEvent::Error(msg) if msg.contains("Blocked by hook:") && msg.contains("disallowed prompt")
        ));
        assert_eq!(wire.recorded_requests().len(), 0);
        assert_eq!(
            std::fs::read_to_string(&end_marker).expect("read end marker"),
            "ended"
        );
    }

    fn write_test_skills(skills_root: &std::path::Path) -> Arc<crate::skills::SkillRegistry> {
        for (subdir, contents) in [
            (
                "always-policy",
                indoc::indoc! {"
                    ---
                    name: always-policy
                    description: Always active session rules
                    activation: always
                    on_tools: read
                    ---

                    Always verify outputs.
                "},
            ),
            (
                "rust-files",
                indoc::indoc! {"
                    ---
                    name: rust-files
                    description: Rust file rules
                    on_files: *.rs
                    ---

                    Follow clippy lints.
                "},
            ),
            (
                "read-tool",
                indoc::indoc! {"
                    ---
                    name: read-tool
                    description: Read tool guidance
                    on_tools: read
                    ---

                    Inspect context around matches.
                "},
            ),
            (
                "manual-first",
                indoc::indoc! {"
                    ---
                    name: manual-first
                    description: Loaded explicitly before matcher runs
                    on_tools: read
                    ---

                    Manual guidance.
                "},
            ),
        ] {
            let skill_dir = skills_root.join(subdir);
            std::fs::create_dir_all(&skill_dir).expect("create skill dir");
            std::fs::write(skill_dir.join("SKILL.md"), contents).expect("write SKILL.md");
        }
        Arc::new(crate::skills::SkillRegistry::discover(&[
            skills_root.to_path_buf()
        ]))
    }

    #[tokio::test]
    async fn skills_inject_always_on_start_and_matchers_once_per_session() {
        let dir = tempdir().expect("create tempdir");
        std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

        let skills = write_test_skills(&dir.path().join("skills"));
        let mut registry = ToolRegistry::with_defaults();
        registry.register(Arc::new(crate::skills::LoadSkillTool::new(Arc::clone(
            &skills,
        ))));

        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_0".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "manual-first" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "lib.rs" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_2".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "lib.rs" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("done".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let mut config = AgentConfig::new("claude-sonnet-5-5");
        config.system = Some("Base system.".into());

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(registry),
            ToolContext::new(dir.path()),
            config,
        )
        .with_skills(skills);

        let events: Vec<AgentEvent> = agent
            .run(vec![Message::user("check lib.rs")])
            .collect()
            .await;

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 4);
        let system = requests[0].system.as_deref().expect("system prompt");
        assert!(system.contains("Base system."));
        assert!(system.contains("<skill name=\"always-policy\">"));
        assert!(system.contains("Always verify outputs."));

        let tool_results: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_results.len(), 3);
        assert!(tool_results[0].contains("Manual guidance."));

        // First read injects matching skills not already loaded at session start or via load_skill.
        assert!(tool_results[1].contains("<skill name=\"read-tool\">"));
        assert!(tool_results[1].contains("Inspect context around matches."));
        assert!(tool_results[1].contains("<skill name=\"rust-files\">"));
        assert!(tool_results[1].contains("Follow clippy lints."));
        assert!(!tool_results[1].contains("always-policy"));
        assert!(!tool_results[1].contains("manual-first"));

        // Second read does not re-inject already loaded skills.
        assert!(!tool_results[2].contains("<skill name="));
    }

    struct FixedPermissionHandler(PermissionDecision);

    #[async_trait]
    impl PermissionHandler for FixedPermissionHandler {
        async fn check(
            &self,
            _tool_name: &str,
            _arguments: &Value,
            _reason: Option<&str>,
        ) -> PermissionDecision {
            self.0
        }
    }

    fn permission_hook_runner(matcher: &str, script: &str) -> HookRunner {
        HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matcher: Some(matcher.into()),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }])
    }

    fn single_read_tool_wire() -> Arc<dyn Wire> {
        Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "note.txt" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("ok".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]))
    }

    #[tokio::test]
    async fn permission_request_hook_and_fallback_handler_gate_tool_calls() {
        let dir = tempdir().expect("create tempdir");
        std::fs::write(dir.path().join("note.txt"), "hello").expect("write note");
        let registry = Arc::new(ToolRegistry::with_defaults());

        let allow = r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#;
        let deny = r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"disallowed"}}'"#;
        let ask = r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"check"}}'"#;

        let cases = [
            (
                "hook deny overrides fallback allow",
                Some(("read", deny)),
                Some(PermissionDecision::Allow),
                true,
                "Permission denied: disallowed",
            ),
            (
                "hook allow short-circuits fallback deny",
                Some(("read", allow)),
                Some(PermissionDecision::Deny),
                false,
                "hello",
            ),
            (
                "hook ask with fallback allow",
                Some(("*", ask)),
                Some(PermissionDecision::Allow),
                false,
                "hello",
            ),
            (
                "hook ask with fallback deny",
                Some(("*", ask)),
                Some(PermissionDecision::Deny),
                true,
                "Permission denied",
            ),
            (
                "hook ask with fallback ask fails closed",
                Some(("*", ask)),
                Some(PermissionDecision::Ask),
                true,
                "approval required",
            ),
            (
                "hook ask without fallback fails closed",
                Some(("*", ask)),
                None,
                true,
                "approval required (check)",
            ),
            (
                "no hook with fallback allow",
                None,
                Some(PermissionDecision::Allow),
                false,
                "hello",
            ),
            (
                "no hook with fallback deny",
                None,
                Some(PermissionDecision::Deny),
                true,
                "Permission denied",
            ),
            (
                "no hook with fallback ask fails closed",
                None,
                Some(PermissionDecision::Ask),
                true,
                "approval required",
            ),
        ];

        for (label, hook, handler, expect_error, expect_substr) in cases {
            let mut agent = Agent::new(
                single_read_tool_wire(),
                Arc::clone(&registry),
                ToolContext::new(dir.path()),
                AgentConfig::new("claude-sonnet-5-5"),
            );
            if let Some((matcher, script)) = hook {
                agent = agent.with_hooks(permission_hook_runner(matcher, script));
            }
            if let Some(decision) = handler {
                agent = agent.with_permission_handler(Arc::new(FixedPermissionHandler(decision)));
            }

            let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    AgentEvent::ToolResult { content, is_error, .. }
                    if *is_error == expect_error && content.contains(expect_substr)
                )),
                "case `{label}` expected is_error={expect_error} containing `{expect_substr}`"
            );
        }
    }

    #[tokio::test]
    async fn pre_compact_hook_returns_compaction_guidance() {
        let dir = tempdir().expect("create tempdir");
        let compact_hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreCompact,
            matcher: None,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"printf '{"systemMessage":"Keep error traces."}'"#.into(),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }]);
        let agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_hooks(compact_hooks);
        assert_eq!(
            agent
                .run_pre_compact_hooks(crate::compaction::CompactionTrigger::Manual, None)
                .await
                .as_deref(),
            Some("Keep error traces.")
        );
    }

    #[tokio::test]
    async fn steering_injects_at_tool_boundary_and_persists_to_session() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session("session-1", "Steering", "claude-sonnet-5-5", "/work")
            .expect("create session");

        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "note.txt", "content": "hi" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Steered reply.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(Arc::clone(&store), "session-1");

        let (tx, rx) = steering_channel();
        assert!(!tx.is_closed());
        tx.send("   ", SteeringMode::Queue)
            .expect("queue blank steering");
        tx.send("Also check formatting.", SteeringMode::Queue)
            .expect("queue steering message");

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Write note.txt")], rx)
            .collect()
            .await;

        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::SteeringInjected {
                content,
                mode: SteeringMode::Queue,
            } if content == "Also check formatting."
        )));

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].messages.last(),
            Some(&Message::user("Also check formatting."))
        );

        let persisted = store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load persisted messages");
        assert_eq!(persisted.len(), 1);
        assert_eq!(
            persisted[0].message,
            Message::user("Also check formatting.")
        );
    }

    #[tokio::test]
    async fn steering_injects_before_completion_when_turns_remain() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::TextDelta("First answer.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Follow-up answer.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        let (tx, rx) = steering_channel();
        tx.send("Refine the answer.", SteeringMode::Queue)
            .expect("queue pre-completion steering");

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Initial prompt")], rx)
            .collect()
            .await;

        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::SteeringInjected {
                content,
                mode: SteeringMode::Queue,
            } if content == "Refine the answer."
        )));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));
    }

    #[test]
    fn agent_rewind_to_user_message_preserves_history_on_storage_error() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session("session-1", "Rewind", "claude-sonnet-5-5", "/work")
            .expect("create session");

        let history = vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
            Message::assistant("reply 1"),
        ];
        {
            let guard = store.lock().expect("lock store");
            for msg in &history {
                guard
                    .append_message("session-1", msg)
                    .expect("append history message");
            }
        }

        let mut agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(Arc::clone(&store), "session-1")
        .with_history(history.clone());

        let err = agent
            .rewind_to_user_message(5)
            .expect_err("out of bounds rewind");
        assert!(matches!(
            err,
            SessionError::InvalidRewindTarget {
                user_turn_index: 5,
                available_turns: 2,
                ..
            }
        ));
        assert_eq!(agent.history(), history.as_slice());

        let deleted = agent.rewind_to_user_message(0).expect("rewind to turn 0");
        assert_eq!(deleted, 3);
        assert_eq!(agent.history(), &[Message::user("turn 0")]);
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages("session-1")
                .expect("load messages")
                .len(),
            1
        );

        agent.history_mut().push(Message::assistant("new reply"));
        assert_eq!(agent.history().len(), 2);
    }

    #[test]
    fn agent_rewind_without_session_store_truncates_in_memory_history() {
        let dir = tempdir().expect("create tempdir");
        let mut agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_history(vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
        ]);

        let removed = agent.rewind_to_user_message(0).expect("rewind in memory");
        assert_eq!(removed, 2);
        assert_eq!(agent.history(), &[Message::user("turn 0")]);
    }

    #[test]
    fn agent_rewind_before_user_message_syncs_session_and_clears_on_zero() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("session-1", "Chat", "claude-sonnet-5-5", "/work")
                .expect("create session");
            for msg in [
                Message::user("turn 0"),
                Message::assistant("reply 0"),
                Message::user("turn 1"),
                Message::assistant("reply 1"),
            ] {
                guard
                    .append_message("session-1", &msg)
                    .expect("append message");
            }
        }

        let mut agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_history(vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
            Message::assistant("reply 1"),
        ])
        .with_session(Arc::clone(&store), "session-1");

        let deleted = agent
            .rewind_before_user_message(1)
            .expect("rewind before turn 1");
        assert_eq!(deleted, 2);
        assert_eq!(
            agent.history(),
            &[Message::user("turn 0"), Message::assistant("reply 0")]
        );
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages("session-1")
                .expect("load messages")
                .len(),
            2
        );

        let cleared = agent
            .rewind_before_user_message(0)
            .expect("rewind before turn 0");
        assert_eq!(cleared, 2);
        assert_eq!(agent.history(), []);
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages("session-1")
                .expect("load messages")
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn steering_whitespace_only_is_ignored_without_extra_turn() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("Done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        let (tx, rx) = steering_channel();
        tx.send("   ", SteeringMode::Queue).expect("queue spaces");
        tx.send("\n\t", SteeringMode::Queue)
            .expect("queue newline and tab");

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Hello")], rx)
            .collect()
            .await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
        );
        assert_eq!(wire.recorded_requests().len(), 1);
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn steering_not_injected_pre_completion_when_max_turns_reached() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("Final.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));

        let mut config = AgentConfig::new("claude-sonnet-5-5");
        config.max_turns = 1;

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            config,
        );

        let (tx, rx) = steering_channel();
        tx.send("Follow up after limit", SteeringMode::Queue)
            .expect("queue steering");

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Hello")], rx)
            .collect()
            .await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
        );
        assert_eq!(wire.recorded_requests().len(), 1);
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn steering_persistence_error_aborts_at_tool_boundary_and_pre_completion() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));

        let tool_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hi" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ])]));
        let tool_agent = Agent::new(
            Arc::clone(&tool_wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(Arc::clone(&store), "missing-session");

        let (tx, rx) = steering_channel();
        tx.send("persist at tool boundary", SteeringMode::Queue)
            .expect("queue steering");
        let tool_events: Vec<AgentEvent> = tool_agent
            .run_with_steering(vec![Message::user("Write note.txt")], rx)
            .collect()
            .await;

        assert!(tool_events.iter().any(|event| matches!(
            event,
            AgentEvent::Error(msg) if msg.contains("missing-session")
        )));
        assert!(
            !tool_events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
        );
        assert!(
            !tool_events
                .iter()
                .any(|event| matches!(event, AgentEvent::Done { .. }))
        );
        assert_eq!(tool_wire.recorded_requests().len(), 1);

        let completion_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("First answer.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));
        let completion_agent = Agent::new(
            Arc::clone(&completion_wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(store, "missing-session");

        let (tx, rx) = steering_channel();
        tx.send("persist before completion", SteeringMode::Queue)
            .expect("queue steering");
        let completion_events: Vec<AgentEvent> = completion_agent
            .run_with_steering(vec![Message::user("Hello")], rx)
            .collect()
            .await;

        assert!(completion_events.iter().any(|event| matches!(
            event,
            AgentEvent::Error(msg) if msg.contains("missing-session")
        )));
        assert!(
            !completion_events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
        );
        assert!(
            !completion_events
                .iter()
                .any(|event| matches!(event, AgentEvent::Done { .. }))
        );
        assert_eq!(completion_wire.recorded_requests().len(), 1);
    }

    #[test]
    fn agent_rewind_to_user_message_preserves_history_when_sqlite_fails_or_in_memory_oob() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let history = vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
        ];

        let mut agent_with_missing_session = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(store, "missing-session")
        .with_history(history.clone());

        let sqlite_err = agent_with_missing_session
            .rewind_to_user_message(0)
            .expect_err("missing session in store");
        assert!(matches!(
            sqlite_err,
            SessionError::NotFound { id } if id == "missing-session"
        ));
        assert_eq!(agent_with_missing_session.history(), history.as_slice());

        let mut in_memory_agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_history(vec![Message::user("turn 0"), Message::assistant("reply 0")]);

        let oob_err = in_memory_agent
            .rewind_to_user_message(1)
            .expect_err("out of bounds in-memory rewind");
        assert!(matches!(
            oob_err,
            SessionError::InvalidRewindTarget {
                session_id,
                user_turn_index: 1,
                available_turns: 1,
            } if session_id.is_empty()
        ));
        assert_eq!(
            in_memory_agent.history(),
            &[Message::user("turn 0"), Message::assistant("reply 0")]
        );
    }

    #[tokio::test]
    async fn steering_not_injected_at_tool_boundary_when_max_turns_reached() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session("session-1", "Max turns", "claude-sonnet-5-5", "/work")
            .expect("create session");

        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hi" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ])]));

        let mut config = AgentConfig::new("claude-sonnet-5-5");
        config.max_turns = 1;

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            config,
        )
        .with_session(Arc::clone(&store), "session-1");

        let (tx, rx) = steering_channel();
        tx.send("Should not be injected on max turns", SteeringMode::Queue)
            .expect("queue steering");

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Write note.txt")], rx)
            .collect()
            .await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 1,
                ..
            })
        ));
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages("session-1")
                .expect("load messages"),
            Vec::new()
        );
    }

    struct GatedStreamWire {
        turns: Mutex<std::collections::VecDeque<Vec<ResponseEvent>>>,
        requests: Mutex<Vec<crate::client::Request>>,
        hold_first_turn: bool,
        first_chunk_sent: Arc<tokio::sync::Notify>,
    }

    impl GatedStreamWire {
        fn new(
            turns: Vec<Vec<ResponseEvent>>,
            hold_first_turn: bool,
            first_chunk_sent: Arc<tokio::sync::Notify>,
        ) -> Self {
            Self {
                turns: Mutex::new(turns.into()),
                requests: Mutex::new(Vec::new()),
                hold_first_turn,
                first_chunk_sent,
            }
        }

        fn recorded_requests(&self) -> Vec<crate::client::Request> {
            self.requests.lock().expect("lock requests").clone()
        }
    }

    #[async_trait]
    impl Wire for GatedStreamWire {
        async fn stream(
            &self,
            request: crate::client::Request,
        ) -> Result<crate::client::EventStream, ClientError> {
            let turn_idx = {
                let mut requests = self.requests.lock().expect("lock requests");
                requests.push(request);
                requests.len() - 1
            };
            let events = self
                .turns
                .lock()
                .expect("lock turns")
                .pop_front()
                .expect("scripted turn");

            let hold = self.hold_first_turn && turn_idx == 0;
            let notify = Arc::clone(&self.first_chunk_sent);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

            tokio::spawn(async move {
                for event in events {
                    if tx.send(Ok(event)).is_err() {
                        return;
                    }
                }
                if hold {
                    notify.notify_one();
                    std::future::pending::<()>().await;
                }
            });

            Ok(Box::pin(futures_util::stream::unfold(
                rx,
                |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
            )))
        }
    }

    struct BlockingTool {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl crate::tools::Tool for BlockingTool {
        fn spec(&self) -> crate::message::ToolSpec {
            crate::message::ToolSpec {
                name: "blocking_tool".into(),
                description: "Blocks until cancelled.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            self.started.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    #[tokio::test]
    async fn interrupt_cancels_in_flight_stream_preserves_partial_text_and_starts_next_turn() {
        let dir = tempdir().expect("create tempdir");
        let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
        let wire = Arc::new(GatedStreamWire::new(
            vec![
                vec![ResponseEvent::TextDelta("Partial ".into())],
                vec![
                    ResponseEvent::TextDelta("Redirected answer.".into()),
                    ResponseEvent::Done(StopReason::EndTurn),
                ],
            ],
            true,
            Arc::clone(&first_chunk_sent),
        ));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        let (tx, rx) = steering_channel();
        let tx_clone = tx.clone();
        let notify_clone = Arc::clone(&first_chunk_sent);
        tokio::spawn(async move {
            notify_clone.notified().await;
            tx_clone
                .send("Switch direction.", SteeringMode::Interrupt)
                .expect("send interrupt");
        });

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Original prompt")], rx)
            .collect()
            .await;

        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TextDelta(text) if text == "Redirected answer."
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::SteeringInjected {
                content,
                mode: SteeringMode::Interrupt,
            } if content == "Switch direction."
        )));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].messages,
            vec![
                Message::user("Original prompt"),
                Message::assistant("Partial "),
                Message::user("Switch direction."),
            ]
        );
    }

    #[tokio::test]
    async fn interrupt_during_stream_strips_unexecuted_tool_calls() {
        let dir = tempdir().expect("create tempdir");
        let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
        let wire = Arc::new(GatedStreamWire::new(
            vec![
                vec![
                    ResponseEvent::TextDelta("Let me check.".into()),
                    ResponseEvent::ToolCall {
                        id: "call_1".into(),
                        name: "write".into(),
                        arguments: json!({ "path": "never.txt", "content": "nope" }),
                        thought_signature: None,
                    },
                ],
                vec![
                    ResponseEvent::TextDelta("Stopped before tool.".into()),
                    ResponseEvent::Done(StopReason::EndTurn),
                ],
            ],
            true,
            Arc::clone(&first_chunk_sent),
        ));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        let (tx, rx) = steering_channel();
        let tx_clone = tx.clone();
        let notify_clone = Arc::clone(&first_chunk_sent);
        tokio::spawn(async move {
            notify_clone.notified().await;
            tx_clone
                .send("Do not write the file.", SteeringMode::Interrupt)
                .expect("send interrupt");
        });

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Write never.txt")], rx)
            .collect()
            .await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolCallStart { .. }))
        );
        assert!(!dir.path().join("never.txt").exists());

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].messages,
            vec![
                Message::user("Write never.txt"),
                Message::assistant("Let me check."),
                Message::user("Do not write the file."),
            ]
        );
    }

    #[tokio::test]
    async fn interrupt_during_tool_execution_emits_cancelled_tool_results_and_injects_steering() {
        let dir = tempdir().expect("create tempdir");
        let started = Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(BlockingTool {
            started: Arc::clone(&started),
        }));

        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "blocking_tool".into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::ToolCall {
                    id: "call_2".into(),
                    name: "blocking_tool".into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta(
                    "Recovered after interrupt.".into(),
                )),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(tools),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        let (tx, rx) = steering_channel();
        let tx_clone = tx.clone();
        let started_clone = Arc::clone(&started);
        tokio::spawn(async move {
            started_clone.notified().await;
            tx_clone
                .send("Abort tools and summarize.", SteeringMode::Interrupt)
                .expect("send interrupt");
        });

        let events: Vec<AgentEvent> = agent
            .run_with_steering(vec![Message::user("Run blocking tools")], rx)
            .collect()
            .await;

        let tool_results: Vec<(&str, &str, bool)> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } => Some((call_id.as_str(), content.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_results,
            vec![
                ("call_1", "Cancelled by user interrupt", true),
                ("call_2", "Cancelled by user interrupt", true),
            ]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::SteeringInjected {
                content,
                mode: SteeringMode::Interrupt,
            } if content == "Abort tools and summarize."
        )));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));
    }

    #[test]
    fn agent_set_history_and_append_session_message() {
        let dir = tempdir().expect("create tempdir");
        let mut agent = Agent::new(
            Arc::new(ScriptedWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        );

        agent.set_history(vec![Message::user("hello")]);
        assert_eq!(agent.history(), &[Message::user("hello")]);
        agent
            .append_session_message(&Message::assistant("no-op"))
            .expect("no-op without session");

        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session("session-1", "Append", "claude-sonnet-5-5", "/work")
            .expect("create session");

        let agent = agent.with_session(Arc::clone(&store), "session-1");
        agent
            .append_session_message(&Message::user("persisted"))
            .expect("append to session");
        let loaded = store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load messages");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].message, Message::user("persisted"));
    }

    #[test]
    fn agent_fork_session_handles_full_turn_detached_and_errors() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(Vec::new()));
        let mut detached = Agent::new(
            Arc::clone(&wire),
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path().to_path_buf()),
            AgentConfig::new("claude-sonnet-5-5"),
        );
        assert_eq!(detached.fork_session(None).expect("detached fork"), None);

        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("session-1", "Fork", "claude-sonnet-5-5", "/work")
                .expect("create session");
            guard
                .append_message("session-1", &Message::user("turn 0"))
                .expect("append turn 0");
            guard
                .append_message("session-1", &Message::assistant("reply 0"))
                .expect("append reply 0");
            guard
                .append_message("session-1", &Message::user("turn 1"))
                .expect("append turn 1");
        }

        let initial_history = vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
        ];
        let mut agent = Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path().to_path_buf()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_session(Arc::clone(&store), "session-1")
        .with_history(initial_history);

        let err = agent
            .fork_session(Some(5))
            .expect_err("out of range turn must fail");
        assert!(matches!(err, SessionError::InvalidRewindTarget { .. }));
        assert_eq!(agent.history().len(), 3);

        let full_fork = agent
            .fork_session(None)
            .expect("full fork")
            .expect("fork id");
        assert_ne!(full_fork, "session-1");
        assert_eq!(agent.history().len(), 3);

        let turn_fork = agent
            .fork_session(Some(0))
            .expect("fork at turn 0")
            .expect("fork id");
        assert_ne!(turn_fork, full_fork);
        assert_eq!(agent.history(), &[Message::user("turn 0")]);
        let stored = store
            .lock()
            .expect("lock store")
            .load_messages(&turn_fork)
            .expect("load forked messages");
        assert_eq!(stored.len(), 1);
    }

    #[tokio::test]
    async fn agent_resolves_attachments_before_wire_stream_and_reports_errors() {
        use crate::attachments::AttachmentResolver;
        use crate::catalog::{CatalogModel, InputModality};
        use crate::config::{AttachmentPolicy, AttachmentsConfig, ProviderWire};
        use crate::message::AttachmentSource;
        use crate::plugin::{PluginManager, PluginManifest};
        use crate::test_support::{ScriptedPlugin, ScriptedReply};

        let model = CatalogModel {
            id: "text-only".into(),
            name: None,
            wire: ProviderWire::OpenAi,
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            input_modalities: vec![InputModality::Text],
            max_attachment_bytes: None,
        };
        let manifest = PluginManifest {
            name: "pdf-converter".into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: vec!["application/pdf".into()],
            hints: Vec::new(),
            compaction: false,
        };
        let plugin = Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("attachment/convert", |_| {
                    ScriptedReply::Result(serde_json::json!({
                        "blocks": [{ "type": "text", "text": "extracted pdf text" }],
                    }))
                })
                .connect()
                .await
                .unwrap(),
        );
        let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));
        let resolver = Arc::new(
            AttachmentResolver::new(AttachmentsConfig::default(), model.clone())
                .with_plugins(plugins),
        );

        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("ok".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));
        let dir = tempdir().unwrap();
        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("text-only"),
        )
        .with_attachment_resolver(resolver);

        let user_msg = Message {
            role: Role::User,
            content: vec![ContentBlock::Attachment {
                media_type: "application/pdf".into(),
                filename: Some("report.pdf".into()),
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                },
            }],
        };

        let events: Vec<_> = agent.run(vec![user_msg.clone()]).collect().await;
        assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].messages[0].content,
            vec![ContentBlock::Text {
                text: "extracted pdf text".into(),
            }]
        );

        // Policy::Error emits AgentEvent::Error without calling wire.
        let err_resolver = Arc::new(AttachmentResolver::new(
            AttachmentsConfig {
                policy: AttachmentPolicy::Error,
                ..AttachmentsConfig::default()
            },
            model,
        ));
        let unused_wire = Arc::new(ScriptedWire::new(Vec::new()));
        let err_agent = Agent::new(
            Arc::clone(&unused_wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("text-only"),
        )
        .with_attachment_resolver(err_resolver);

        let err_events: Vec<_> = err_agent.run(vec![user_msg]).collect().await;
        assert!(matches!(
            err_events.as_slice(),
            [AgentEvent::Error(msg)] if msg.contains("application/pdf")
        ));
        assert_eq!(unused_wire.recorded_requests().len(), 0);
    }

    #[tokio::test]
    async fn run_with_cancel_aborts_in_flight_stream_and_fires_session_end_hook() {
        let dir = tempdir().expect("create tempdir");
        let log_file = dir.path().join("hooks.log");
        let hooks = HookRunner::new(vec![sh_hook(
            HookEvent::SessionEnd,
            None,
            format!("echo SessionEnd >> '{}'", log_file.display()),
        )]);

        let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
        let wire = Arc::new(GatedStreamWire::new(
            vec![vec![ResponseEvent::TextDelta("partial".into())]],
            true,
            Arc::clone(&first_chunk_sent),
        ));
        let agent = Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_hooks(hooks);

        let cancel = super::CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            first_chunk_sent.notified().await;
            cancel_clone.cancel();
        });

        let events: Vec<AgentEvent> = agent
            .run_with_cancel(vec![Message::user("hi")], cancel)
            .collect()
            .await;

        assert!(events.contains(&AgentEvent::TextDelta("partial".into())));
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, AgentEvent::Done { .. }))
        );

        let log = std::fs::read_to_string(&log_file).expect("read hook log");
        assert_eq!(log.trim(), "SessionEnd");
    }

    #[tokio::test]
    async fn manual_compact_persists_refreshes_system_and_falls_back_from_failing_plugin() {
        use crate::compaction::{CompactionTrigger, SUMMARY_OPEN_TAG};
        use crate::plugin::{PluginManager, PluginManifest, RpcError};
        use crate::test_support::{ScriptedPlugin, ScriptedReply};

        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
        {
            let guard = store.lock().unwrap();
            guard
                .create_session("session-compact", "Compact", "mock-model", "/work")
                .unwrap();
            guard
                .append_message("session-compact", &Message::user("first"))
                .unwrap();
            guard
                .append_message("session-compact", &Message::assistant("reply"))
                .unwrap();
            guard
                .append_message("session-compact", &Message::user("second"))
                .unwrap();
        }

        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("## Goal\nFallback summary".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));

        let failing_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "bad-compactor".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: true,
            })
            .on_request("compaction/compact", |_| {
                ScriptedReply::Error(RpcError::method_not_found("compaction/compact"))
            })
            .connect()
            .await
            .unwrap(),
        );

        let mut cfg = AgentConfig::new("mock-model");
        cfg.compaction.keep_recent_tokens = 0;

        let mut agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_session(Arc::clone(&store), "session-compact")
        .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])))
        .with_system_refresher(Arc::new(|| Some("refreshed system".into())))
        .with_history(vec![
            Message::user("first"),
            Message::assistant("reply"),
            Message::user("second"),
        ]);

        let outcome = agent
            .compact(CompactionTrigger::Manual, Some("focus on goal"))
            .await
            .expect("manual compact");
        assert_eq!(outcome.before_messages, 3);
        assert_eq!(outcome.after_messages, 2);
        assert!(outcome.summary.contains(SUMMARY_OPEN_TAG));
        assert!(outcome.summary.contains("Fallback summary"));
        assert_eq!(agent.config.system.as_deref(), Some("refreshed system"));

        let latest = store
            .lock()
            .unwrap()
            .latest_compaction("session-compact")
            .unwrap()
            .expect("persisted compaction");
        assert_eq!(latest.up_to_seq, 1);
        assert_eq!(latest.trigger, "manual");
    }

    #[tokio::test]
    async fn auto_compact_triggers_in_run_loop_when_context_fill_reaches_threshold() {
        use crate::compaction::CompactionTrigger;

        let dir = tempdir().expect("create tempdir");
        // Turn 1: tool call + high usage exceeding threshold -> triggers auto-compact before turn 2.
        // Compaction call: returns summary.
        // Turn 2: final answer.
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "out.txt", "content": "hi\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Usage(Usage {
                    input_tokens: 9_000,
                    output_tokens: 500,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("## Goal\nAuto summary".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("All done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let mut cfg = AgentConfig::new("mock-model");
        cfg.context_window = Some(10_000);
        cfg.compaction.auto_compact_pct = 80;
        cfg.compaction.reserve_tokens = 1_000;
        cfg.compaction.keep_recent_tokens = 0;

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_system_refresher(Arc::new(|| Some("fresh-sys".into())));

        let events: Vec<AgentEvent> = agent
            .run(vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("write out.txt"),
            ])
            .collect()
            .await;

        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::Compacted {
                trigger: CompactionTrigger::Auto,
                ..
            }
        )));
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].system.as_deref(), Some("fresh-sys"));
    }

    #[tokio::test]
    async fn auto_compact_disabled_skips_compaction_and_zero_pct_triggers_on_any_usage() {
        use crate::compaction::CompactionTrigger;

        let dir = tempdir().expect("create tempdir");

        // compaction.enabled = false skips auto-compaction even when context fill exceeds threshold.
        let disabled_wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "disabled.txt", "content": "hi\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Usage(Usage {
                    input_tokens: 9_000,
                    output_tokens: 500,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("All done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let mut disabled_cfg = AgentConfig::new("mock-model");
        disabled_cfg.context_window = Some(10_000);
        disabled_cfg.compaction.enabled = false;
        disabled_cfg.compaction.auto_compact_pct = 80;
        disabled_cfg.compaction.reserve_tokens = 1_000;
        disabled_cfg.compaction.keep_recent_tokens = 0;

        let disabled_agent = Agent::new(
            Arc::clone(&disabled_wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            disabled_cfg,
        );
        let disabled_events: Vec<AgentEvent> = disabled_agent
            .run(vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("write disabled.txt"),
            ])
            .collect()
            .await;

        assert!(
            !disabled_events
                .iter()
                .any(|ev| matches!(ev, AgentEvent::Compacted { .. })),
            "disabled compaction must not emit AgentEvent::Compacted"
        );
        assert_eq!(disabled_wire.recorded_requests().len(), 2);

        // auto_compact_pct = 0 sets effective_threshold to 0, so compaction triggers immediately
        // before turn 1 (even when last_context_fill is 0).
        let zero_pct_wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::TextDelta("## Goal\nZero pct summary".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("All done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let mut zero_pct_cfg = AgentConfig::new("mock-model");
        zero_pct_cfg.context_window = Some(10_000);
        zero_pct_cfg.compaction.enabled = true;
        zero_pct_cfg.compaction.auto_compact_pct = 0;
        zero_pct_cfg.compaction.keep_recent_tokens = 0;

        let zero_pct_agent = Agent::new(
            Arc::clone(&zero_pct_wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            zero_pct_cfg,
        );
        let zero_pct_events: Vec<AgentEvent> = zero_pct_agent
            .run(vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("next turn"),
            ])
            .collect()
            .await;

        assert!(zero_pct_events.iter().any(|ev| matches!(
            ev,
            AgentEvent::Compacted {
                trigger: CompactionTrigger::Auto,
                ..
            }
        )));
        assert_eq!(zero_pct_wire.recorded_requests().len(), 2);
    }

    #[tokio::test]
    async fn incremental_compact_with_prefix_len_one_preserves_kept_messages_on_reload() {
        use crate::compaction::CompactionTrigger;

        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
        {
            let guard = store.lock().unwrap();
            guard
                .create_session("session-inc", "Incremental", "mock-model", "/work")
                .unwrap();
            guard
                .append_message("session-inc", &Message::user("u0"))
                .unwrap();
            guard
                .append_message("session-inc", &Message::assistant("a0"))
                .unwrap();
            guard
                .append_message("session-inc", &Message::user("u1"))
                .unwrap();
            guard
                .record_compaction(
                    "session-inc",
                    1,
                    "<compaction-summary>\nFirst summary\n</compaction-summary>",
                    "manual",
                )
                .unwrap();
        }

        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("Updated summary".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));

        let mut cfg = AgentConfig::new("mock-model");
        cfg.compaction.keep_recent_tokens = 0;

        let initial_active = store
            .lock()
            .unwrap()
            .load_active_messages("session-inc")
            .unwrap();
        assert_eq!(initial_active.len(), 2);

        let mut agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_session(Arc::clone(&store), "session-inc")
        .with_history(initial_active);

        // Active history is [prev_summary, u1], so cut = 1 (compacted_prefix_len == 1).
        let outcome = agent
            .compact(CompactionTrigger::Manual, None)
            .await
            .expect("incremental compact");
        assert_eq!(outcome.compacted_prefix_len, 1);

        let reloaded = store
            .lock()
            .unwrap()
            .load_active_messages("session-inc")
            .unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[1], Message::user("u1"));
    }

    #[test]
    fn post_compaction_rewind_and_fork_reload_history_from_sqlite() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
        let messages = [
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
            Message::assistant("a1"),
            Message::user("u2"),
            Message::assistant("a2"),
        ];
        {
            let guard = store.lock().unwrap();
            guard
                .create_session("session-post-compact", "PostCompact", "mock-model", "/work")
                .unwrap();
            for message in &messages {
                guard
                    .append_message("session-post-compact", message)
                    .unwrap();
            }
            guard
                .record_compaction(
                    "session-post-compact",
                    3,
                    "<compaction-summary>\nCompacted u0..a1\n</compaction-summary>",
                    "manual",
                )
                .unwrap();
        }

        let wire = Arc::new(ScriptedWire::new(Vec::new()));
        let initial_active = store
            .lock()
            .unwrap()
            .load_active_messages("session-post-compact")
            .unwrap();
        assert_eq!(initial_active.len(), 3);

        let mut agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        )
        .with_session(Arc::clone(&store), "session-post-compact")
        .with_history(initial_active);

        // Fork at user turn 1 (u1), which predates the compaction boundary.
        let fork_id = agent
            .fork_session(Some(1))
            .expect("fork after compaction")
            .expect("fork id");
        let expected_fork = store
            .lock()
            .unwrap()
            .load_active_messages(&fork_id)
            .unwrap();
        assert_eq!(agent.history, expected_fork);
        assert_eq!(
            agent.history,
            vec![
                Message::user("u0"),
                Message::assistant("a0"),
                Message::user("u1"),
            ]
        );

        // Rewind the forked session before user turn 1 -> leaves [u0, a0].
        agent
            .rewind_before_user_message(1)
            .expect("rewind before u1");
        let expected_before = store
            .lock()
            .unwrap()
            .load_active_messages(&fork_id)
            .unwrap();
        assert_eq!(agent.history, expected_before);
        assert_eq!(
            agent.history,
            vec![Message::user("u0"), Message::assistant("a0")]
        );

        // Rewind the original compacted session to user turn 0 (u0), invalidating the compaction.
        let orig_active = store
            .lock()
            .unwrap()
            .load_active_messages("session-post-compact")
            .unwrap();
        let mut orig_agent = Agent::new(
            wire as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("mock-model"),
        )
        .with_session(Arc::clone(&store), "session-post-compact")
        .with_history(orig_active);

        orig_agent
            .rewind_to_user_message(0)
            .expect("rewind to u0 after compaction");
        let expected_orig = store
            .lock()
            .unwrap()
            .load_active_messages("session-post-compact")
            .unwrap();
        assert_eq!(orig_agent.history, expected_orig);
        assert_eq!(orig_agent.history, vec![Message::user("u0")]);
    }
}
