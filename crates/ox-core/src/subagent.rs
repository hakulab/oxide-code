//! Unified subagent spawning (`Agent` + [`SpawnSpec`]) and the `invoke_subagent` tool.

mod progress;
mod resolver;
mod spec;
pub mod team;
mod tool;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use indoc::{formatdoc, indoc};
use ox_sys::sync::{lock_unpoisoned, read_unpoisoned};
use serde_json::Value;

#[cfg(test)]
use self::progress::{DEFAULT_PROGRESS_THROTTLE, MAX_PROGRESS_DETAIL_CHARS};
use self::progress::{SubagentProgressTracker, next_event_with_progress};
use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_STOP_BLOCKS, PermissionHandler,
    RunOptions, append_system_context,
};
use crate::attachments::AttachmentResolver;
use crate::client::{ReasoningEffort, Usage, Wire};
use crate::config::{AgentProfile, CompactionConfig};
use crate::hooks::{HookEvent, HookInput, HookRunner};
use crate::mailbox::SEND_MESSAGE_TOOL_NAME;
#[cfg(doc)]
use crate::message::ToolSpec;
use crate::message::{ContentBlock, Message, Role};
use crate::permissions::SessionMode;
use crate::plugin::{PluginManager, PromptSectionsParams};
use crate::prompt::{SystemPromptBuilder, render_template};
use crate::session::{
    DEFAULT_SESSION_TITLE, ForkPoint, SessionError, SessionStore, generate_session_id,
    with_session_store,
};
use crate::tools::{ToolContext, ToolProgressSink, ToolRegistry};

pub use self::resolver::{
    ConfigModelResolver, DefaultModelSummary, ModelResolution, ModelResolver, ResolvedModelTarget,
};
pub(crate) use self::resolver::{log_raw_model_fallback, raw_model_fallback_note};
pub use self::spec::{
    DEFAULT_MAX_DEPTH, ForkedSession, SpawnContext, SpawnError, SpawnLifecycle, SpawnPersistence,
    SpawnResult, SpawnRun, SpawnSpec,
};
pub use self::team::{
    ForegroundSubagentHandle, PromoteOutcome, TeamEvent, TeamHandle, TeamSpawnOptions,
    TeammateSnapshot, TeammateState,
};
pub use self::tool::{INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool};

const MAX_SPAWN_TITLE_CHARS: usize = 80;
const MAX_FORK_REMOVED_TOOLS: usize = 20;

static SUBAGENT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Clones `tools` keeping only entries permitted by `allowed_tools` and `read_only`.
///
/// When `read_only` is `true`, only tools declaring [`ToolSpec::read_only`] as `true` are kept
/// before `allowed_tools` is applied.
#[must_use]
pub fn filter_tool_registry(
    tools: &ToolRegistry,
    allowed_tools: Option<&[String]>,
    read_only: bool,
) -> ToolRegistry {
    let allowed_set: Option<HashSet<&str>> =
        allowed_tools.map(|list| list.iter().map(String::as_str).collect());
    let mut filtered = if read_only {
        ToolRegistry::new_read_only()
    } else {
        ToolRegistry::new()
    }
    .with_subagent_only(true);

    for (tool, tool_spec) in tools.iter_available_for_subagent() {
        if read_only && !tool_spec.read_only {
            continue;
        }
        if let Some(allowed) = &allowed_set
            && !allowed.contains(tool_spec.name.as_str())
        {
            continue;
        }
        filtered.register(tool);
    }

    filtered
}

/// Factory that spawns real [`Agent`] instances from a [`SpawnSpec`].
#[derive(Clone)]
pub struct AgentSpawner {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    default_model: String,
    default_context_window: Option<u64>,
    default_max_output_tokens: Option<u32>,
    default_reasoning_effort: Option<ReasoningEffort>,
    default_server_tools: Vec<Value>,
    default_extra_body: BTreeMap<String, Value>,
    default_system: Option<String>,
    default_max_turns: Option<usize>,
    default_max_stop_blocks: usize,
    default_max_parallel_tool_calls: Option<usize>,
    default_max_depth: usize,
    default_compaction: CompactionConfig,
    current_depth: usize,
    hooks: HookRunner,
    plugins: Option<Arc<PluginManager>>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Option<Arc<RwLock<SessionMode>>>,
    max_parallel_tool_calls_handle: Option<Arc<AtomicUsize>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_id: Option<String>,
    trusted: Option<bool>,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    profiles: Arc<BTreeMap<String, AgentProfile>>,
    team: Option<Weak<TeamHandle>>,
    send_message_rebound: bool,
}

impl AgentSpawner {
    /// Creates a new [`AgentSpawner`] with unlimited default turns and [`DEFAULT_MAX_DEPTH`].
    pub fn new(
        wire: Arc<dyn Wire>,
        tools: Arc<ToolRegistry>,
        default_model: impl Into<String>,
    ) -> Self {
        Self {
            wire,
            tools,
            default_model: default_model.into(),
            default_context_window: None,
            default_max_output_tokens: None,
            default_reasoning_effort: None,
            default_server_tools: Vec::new(),
            default_extra_body: BTreeMap::new(),
            default_system: None,
            default_max_turns: None,
            default_max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
            default_max_parallel_tool_calls: None,
            default_max_depth: DEFAULT_MAX_DEPTH,
            default_compaction: CompactionConfig::default(),
            current_depth: 0,
            hooks: HookRunner::default(),
            plugins: None,
            attachment_resolver: None,
            permission_handler: None,
            session_mode: None,
            max_parallel_tool_calls_handle: None,
            session_store: None,
            session_id: None,
            trusted: None,
            model_resolver: None,
            profiles: Arc::new(BTreeMap::new()),
            team: None,
            send_message_rebound: false,
        }
    }

    /// Creates an [`AgentSpawner`] inheriting wire, tools, model defaults, system prompt, hooks,
    /// plugins, attachment resolver, and session store from `agent`.
    pub fn from_agent(agent: &Agent) -> Self {
        let config = agent.config();
        let mut spawner = Self::new(
            Arc::clone(agent.wire()),
            Arc::clone(agent.tools()),
            config.model.clone(),
        )
        .with_default_system(config.system.clone())
        .with_max_turns(config.max_turns)
        .with_max_stop_blocks(config.max_stop_blocks)
        .with_max_parallel_tool_calls(config.max_parallel_tool_calls)
        .with_hooks(agent.hooks().clone());

        spawner.default_context_window = config.context_window;
        spawner.default_max_output_tokens = config.max_output_tokens;
        spawner.default_reasoning_effort = config.reasoning_effort;
        spawner
            .default_server_tools
            .clone_from(&config.server_tools);
        spawner.default_extra_body.clone_from(&config.extra_body);
        spawner.default_compaction = config.compaction.clone();
        spawner.plugins = agent.plugins().cloned();
        spawner.attachment_resolver = agent.attachment_resolver().cloned();
        spawner.permission_handler = agent.permission_handler().cloned();
        spawner.session_mode = Some(agent.session_mode_handle());
        spawner.max_parallel_tool_calls_handle = Some(agent.max_parallel_tool_calls_handle());
        spawner.session_store = agent.session().map(|(store, _)| Arc::clone(store));
        spawner.session_id = agent
            .session()
            .map(|(_, id)| id.to_owned())
            .or_else(|| agent.tool_ctx().session_id.clone());
        spawner.trusted = agent.tool_ctx().trusted;
        spawner
    }

    /// Attaches a shared [`SessionMode`] handle propagated into spawned subagents.
    #[must_use]
    pub fn with_session_mode_handle(mut self, handle: Arc<RwLock<SessionMode>>) -> Self {
        self.session_mode = Some(handle);
        self
    }

    /// Attaches a shared parallel tool concurrency handle (`0` = unlimited, `>= 1` = cap)
    /// propagated into spawned subagents.
    #[must_use]
    pub fn with_max_parallel_tool_calls_handle(mut self, handle: Arc<AtomicUsize>) -> Self {
        self.max_parallel_tool_calls_handle = Some(handle);
        self
    }

    /// Sets the default system prompt inherited by forked spawns when `system_prompt` is `None`.
    #[must_use]
    pub fn with_default_system(mut self, system: Option<String>) -> Self {
        self.default_system = system;
        self
    }

    /// Overrides the default maximum turns for spawned agents (`None` means unlimited).
    #[must_use]
    pub fn with_max_turns(mut self, max_turns: Option<usize>) -> Self {
        self.default_max_turns = max_turns;
        self
    }

    /// Overrides the default maximum `Stop` hook blocks for spawned agents.
    #[must_use]
    pub fn with_max_stop_blocks(mut self, max_stop_blocks: usize) -> Self {
        self.default_max_stop_blocks = max_stop_blocks;
        self
    }

    /// Overrides the default parallel tool-wave concurrency cap for spawned agents (`None` runs
    /// each parallel wave unbounded).
    #[must_use]
    pub fn with_max_parallel_tool_calls(mut self, max_parallel_tool_calls: Option<usize>) -> Self {
        self.default_max_parallel_tool_calls = max_parallel_tool_calls;
        self
    }

    /// Overrides the default maximum nesting depth for spawned agents.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.default_max_depth = max_depth;
        self
    }

    /// Sets the current nesting depth (used when constructing child spawners).
    #[must_use]
    pub fn with_depth(mut self, depth: usize) -> Self {
        self.current_depth = depth;
        self
    }

    /// Attaches a [`HookRunner`] passed to every spawned [`Agent`] when `fire_hooks` is `true`.
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
        self
    }

    /// Attaches a [`PluginManager`] passed to every spawned [`Agent`].
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginManager>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Attaches a fallback [`PermissionHandler`] passed to every spawned [`Agent`].
    #[must_use]
    pub fn with_permission_handler(mut self, handler: Arc<dyn PermissionHandler>) -> Self {
        self.permission_handler = Some(handler);
        self
    }

    /// Attaches a [`SessionStore`] used for [`SpawnPersistence::PersistNew`] and
    /// [`SpawnPersistence::AttachSession`] runs.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Sets the workspace trust state propagated to spawned agents and `SubagentStop` hooks.
    #[must_use]
    pub const fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.trusted = Some(trusted);
        self
    }

    /// Attaches a [`ModelResolver`] for cross-provider profile and model resolution.
    #[must_use]
    pub fn with_model_resolver(mut self, resolver: Arc<dyn ModelResolver>) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    /// Attaches named [`AgentProfile`] definitions for subagent delegation.
    #[must_use]
    pub fn with_profiles(mut self, profiles: Arc<BTreeMap<String, AgentProfile>>) -> Self {
        self.profiles = profiles;
        self
    }

    /// Attaches a weak reference to a [`TeamHandle`] so nested `invoke_subagent` calls inherit
    /// background spawning without creating a reference cycle.
    #[must_use]
    pub fn with_team(mut self, team: &Arc<TeamHandle>) -> Self {
        self.team = Some(Arc::downgrade(team));
        self
    }

    /// Spawns an [`Agent`] configured by `spec`, runs it to completion, and collects its output.
    pub async fn spawn(&self, spec: SpawnSpec) -> Result<SpawnResult, SpawnError> {
        self.spawn_with_options(spec, RunOptions::default()).await
    }

    /// Spawns an [`Agent`] configured by `spec` and `options`, runs it to completion, persists
    /// newly produced messages when configured, and collects its output.
    pub async fn spawn_with_options(
        &self,
        spec: SpawnSpec,
        options: RunOptions,
    ) -> Result<SpawnResult, SpawnError> {
        self.spawn_with_progress(spec, options, None).await
    }

    /// Spawns an [`Agent`] configured by `spec` and `options`, forwarding throttled live
    /// progress updates to `progress` while running to completion.
    pub async fn spawn_with_progress(
        &self,
        mut spec: SpawnSpec,
        options: RunOptions,
        progress: Option<ToolProgressSink>,
    ) -> Result<SpawnResult, SpawnError> {
        let is_new_session = matches!(spec.persistence, SpawnPersistence::PersistNew { .. });
        let prefix_len = spec.context.history_len();
        let (_, mut run) = self.start_agent(&mut spec, options).await?;
        let mut progress = progress.map(SubagentProgressTracker::started);

        let step = drive_spawn_stream(
            self,
            &mut run,
            false,
            &mut progress,
            || false,
            |event, tracker| {
                if let Some(tracker) = tracker {
                    tracker.observe(event);
                }
            },
        )
        .await;

        let outcome = match step.outcome {
            SpawnStreamOutcome::Done {
                model,
                reason,
                turns,
                usage,
                messages,
                fallback_text,
            } => self
                .persist_completed_spawn(
                    run.session_id.as_deref(),
                    &messages,
                    is_new_session,
                    prefix_len,
                    step.compacted,
                )
                .await
                .map(|()| SpawnResult {
                    model,
                    text: extract_final_assistant_text(&messages).unwrap_or(fallback_text),
                    usage,
                    turns,
                    stop_reason: reason,
                    messages: match spec.lifecycle {
                        SpawnLifecycle::OneShot => Vec::new(),
                        SpawnLifecycle::Persistent => messages,
                    },
                    session_id: run.session_id.clone(),
                }),
            SpawnStreamOutcome::Failed(err) => Err(SpawnError::AgentError(err)),
            SpawnStreamOutcome::UnexpectedEnd => Err(SpawnError::UnexpectedEnd),
        };

        let last_assistant_message = outcome
            .as_ref()
            .ok()
            .filter(|result| !result.text.is_empty())
            .map(|result| result.text.clone());
        self.run_subagent_stop_for_spec(&spec, run.session_id.as_deref(), last_assistant_message)
            .await;

        outcome
    }

    /// Spawns an [`Agent`] configured by `spec` and `options`, returning its live event stream and
    /// resolved persisted session identifier without waiting for completion.
    ///
    /// Callers driving the returned stream directly are responsible for persisting completed
    /// messages from [`AgentEvent::Done`] and firing [`HookEvent::SubagentStop`] if desired.
    ///
    /// [`HookEvent::SubagentStop`]: crate::hooks::HookEvent::SubagentStop
    pub fn spawn_stream(
        &self,
        mut spec: SpawnSpec,
        options: RunOptions,
    ) -> Result<SpawnRun, SpawnError> {
        self.start_agent_sync(&mut spec, options)
            .map(|(_, run)| run)
    }

    /// Spawns an [`Agent`] configured by `spec` and `options` without blocking an async worker
    /// thread, returning its live event stream and resolved persisted session identifier.
    ///
    /// Callers driving the returned stream directly are responsible for persisting completed
    /// messages from [`AgentEvent::Done`] and firing [`HookEvent::SubagentStop`] if desired.
    ///
    /// [`HookEvent::SubagentStop`]: crate::hooks::HookEvent::SubagentStop
    pub async fn spawn_stream_async(
        &self,
        mut spec: SpawnSpec,
        options: RunOptions,
    ) -> Result<SpawnRun, SpawnError> {
        self.start_agent(&mut spec, options)
            .await
            .map(|(_, run)| run)
    }

    async fn start_agent(
        &self,
        spec: &mut SpawnSpec,
        options: RunOptions,
    ) -> Result<(Agent, SpawnRun), SpawnError> {
        self.start_agent_guarded(spec, options, None).await
    }

    async fn start_agent_guarded(
        &self,
        spec: &mut SpawnSpec,
        options: RunOptions,
        session_guard: Option<&SpawnSessionGuard>,
    ) -> Result<(Agent, SpawnRun), SpawnError> {
        let (target, config) = self.prepare_spawn(spec).await?;
        let persisted_session_id = self
            .resolve_session_id_guarded(
                &spec.persistence,
                &spec.prompt,
                &target.model,
                &spec.cwd,
                session_guard,
            )
            .await?;
        let mut agent =
            self.build_spawn_agent(spec, &target, config, persisted_session_id.as_deref());
        if let (Some(store), Some(id)) = (&self.session_store, &persisted_session_id) {
            agent = agent
                .with_session_async(Arc::clone(store), id.clone())
                .await;
        }
        let messages = std::mem::take(&mut spec.context).into_history();
        let prompt = std::mem::take(&mut spec.prompt);
        let run = SpawnRun::start(&agent, target, messages, prompt, options);
        Ok((agent, run))
    }

    async fn prepare_spawn(
        &self,
        spec: &SpawnSpec,
    ) -> Result<(ResolvedModelTarget, AgentConfig), SpawnError> {
        let (target, mut config) = self.prepare_spawn_target_and_config(spec)?;
        let is_fork = matches!(spec.context, SpawnContext::Fork(_));
        if let Some(plugins) = &self.plugins
            && (!is_fork || !spec.pinned_context.is_empty())
        {
            let params = PromptSectionsParams {
                cwd: Some(spec.cwd.clone()),
                trusted: spec.trusted.or(self.trusted),
                pinned_context: spec.pinned_context.clone(),
            };
            let (sections, context_tags) = plugins.collect_prompt_sections(&params).await;
            let profile = spec
                .profile
                .as_deref()
                .and_then(|name| self.profiles.get(name));
            let mut section_builder = SystemPromptBuilder::new();
            section_builder.extend_sections(sections);
            if let Some(profile) = profile {
                section_builder
                    .filter_sections(profile.sections.as_deref(), &profile.exclude_sections);
            }
            for section in section_builder.sections() {
                let body = section.content.trim();
                let already_present = is_fork
                    && config
                        .system
                        .as_deref()
                        .is_some_and(|existing| existing.contains(body));
                if !body.is_empty() && !already_present {
                    append_system_context(&mut config.system, body);
                }
            }
            for tag in context_tags {
                if !config.preloaded_context_tags.contains(&tag) {
                    config.preloaded_context_tags.push(tag);
                }
            }
        }
        Ok((target, config))
    }

    fn start_agent_sync(
        &self,
        spec: &mut SpawnSpec,
        options: RunOptions,
    ) -> Result<(Agent, SpawnRun), SpawnError> {
        let (target, config) = self.prepare_spawn_target_and_config(spec)?;
        let persisted_session_id = self.resolve_session_id_sync(
            &spec.persistence,
            &spec.prompt,
            &target.model,
            &spec.cwd,
        )?;
        let mut agent =
            self.build_spawn_agent(spec, &target, config, persisted_session_id.as_deref());
        if let (Some(store), Some(id)) = (&self.session_store, &persisted_session_id) {
            agent = agent.with_session(Arc::clone(store), id.clone());
        }
        let messages = std::mem::take(&mut spec.context).into_history();
        let prompt = std::mem::take(&mut spec.prompt);
        let run = SpawnRun::start(&agent, target, messages, prompt, options);
        Ok((agent, run))
    }

    fn prepare_spawn_target_and_config(
        &self,
        spec: &SpawnSpec,
    ) -> Result<(ResolvedModelTarget, AgentConfig), SpawnError> {
        let max_depth = spec.max_depth.unwrap_or(self.default_max_depth);
        if self.current_depth >= max_depth {
            return Err(SpawnError::MaxDepthExceeded {
                depth: self.current_depth,
                max_depth,
            });
        }
        let target = self.resolve_model_target(spec)?;
        let config = self.build_agent_config(spec, &target);
        Ok((target, config))
    }

    fn build_spawn_agent(
        &self,
        spec: &mut SpawnSpec,
        target: &ResolvedModelTarget,
        mut config: AgentConfig,
        persisted_session_id: Option<&str>,
    ) -> Agent {
        let effective_session_id = persisted_session_id
            .map(str::to_owned)
            .or_else(|| spec.session_id.clone())
            .or_else(|| self.session_id.clone());
        let agent_id = spec.agent_id.take().unwrap_or_else(generate_subagent_id);

        let effective_mode = self
            .session_mode
            .as_ref()
            .map_or_else(SessionMode::default, |handle| *read_unpoisoned(handle));
        let child_read_only = spec.read_only
            || (spec.lifecycle != SpawnLifecycle::Persistent
                && effective_mode == SessionMode::Plan);
        let child_tools = self.build_child_registry(spec, child_read_only);
        if matches!(spec.context, SpawnContext::Fork(_))
            && let Some(notice) =
                format_fork_tool_restriction_notice(&self.tools, &child_tools, child_read_only)
        {
            append_system_context(&mut config.system, &notice);
        }
        let mut tool_ctx = ToolContext::new(spec.cwd.clone()).with_agent_id(agent_id);
        let effective_trust = spec.trusted.or(self.trusted);
        if let Some(trusted) = effective_trust {
            tool_ctx = tool_ctx.with_trusted(trusted);
        }
        if let Some(session_id) = effective_session_id {
            tool_ctx = tool_ctx.with_session_id(session_id);
        }

        let mut agent = Agent::new(Arc::clone(&target.wire), child_tools, tool_ctx, config);
        if matches!(spec.context, SpawnContext::Fresh) {
            agent = agent.with_deferred_tool_catalog();
        }
        if let Some(handle) = &self.session_mode {
            agent = agent.with_session_mode_handle(Arc::clone(handle));
        }
        if let Some(handle) = &self.max_parallel_tool_calls_handle {
            agent = agent.with_max_parallel_tool_calls_handle(Arc::clone(handle));
        }
        if spec.fire_hooks {
            agent = agent.with_hooks(self.hooks.clone());
        }
        if let Some(plugins) = &self.plugins {
            agent = agent.with_plugins(Arc::clone(plugins));
        }
        if persisted_session_id.is_none() {
            agent = agent.with_telemetry_session_id(format!("subagent-{}", generate_session_id()));
            agent.enable_late_session_binding();
        }
        let parent_cost_session_id = match &spec.persistence {
            SpawnPersistence::PersistNew {
                parent_session_id: Some(parent_id),
                ..
            } => Some(parent_id.as_str()),
            _ => None,
        }
        .or(spec.session_id.as_deref())
        .or(self.session_id.as_deref());
        if let (Some(store), Some(parent_id)) = (&self.session_store, parent_cost_session_id)
            && persisted_session_id != Some(parent_id)
        {
            agent = agent.with_parent_cost_session(Arc::clone(store), parent_id.to_owned());
        }
        agent.set_attachment_resolver(self.attachment_resolver_for(target));
        if let Some(handler) = &self.permission_handler {
            agent = agent.with_permission_handler(Arc::clone(handler));
        }
        agent.without_steering_persistence()
    }

    /// Forks persisted session `source_id` at `at` with an optional `title`, returning the child
    /// session record and its hydrated active messages.
    pub fn fork_session(
        &self,
        source_id: &str,
        at: ForkPoint,
        title: Option<&str>,
    ) -> Result<ForkedSession, SpawnError> {
        let Some(store) = &self.session_store else {
            return Err(SpawnError::SessionError(
                "no session store attached to spawner".to_owned(),
            ));
        };
        let guard = lock_unpoisoned(store);
        fork_session_in_store(&guard, source_id, at, title)
    }

    /// Forks persisted session `source_id` at `at` with an optional `title` without blocking an
    /// async worker thread.
    pub async fn fork_session_async(
        &self,
        source_id: &str,
        at: ForkPoint,
        title: Option<&str>,
    ) -> Result<ForkedSession, SpawnError> {
        let Some(store) = &self.session_store else {
            return Err(SpawnError::SessionError(
                "no session store attached to spawner".to_owned(),
            ));
        };
        let source_id = source_id.to_owned();
        let title = title.map(str::to_owned);
        with_session_store(store, move |guard| {
            fork_session_in_store(guard, &source_id, at, title.as_deref())
        })
        .await
    }

    /// Persists new messages from a completed spawn run into `session_id`.
    ///
    /// When `compacted` is `true`, skips the currently active persisted prefix (such as the
    /// recorded compaction summary and any retained prior messages) instead of `prefix_len`
    /// so post-compaction messages are neither dropped nor duplicated.
    pub fn persist_spawn_messages_with_compaction(
        &self,
        session_id: Option<&str>,
        messages: &[Message],
        prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SpawnError> {
        let (Some(store), Some(session_id)) = (&self.session_store, session_id) else {
            return Ok(());
        };
        let store = lock_unpoisoned(store);
        store
            .append_turn_messages(session_id, messages, prefix_len, compacted)
            .map_err(|err| SpawnError::SessionError(err.to_string()))
    }

    /// Persists new messages from a completed spawn run into `session_id` without blocking an
    /// async worker thread.
    pub async fn persist_spawn_messages_with_compaction_async(
        &self,
        session_id: Option<&str>,
        messages: &[Message],
        prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SpawnError> {
        self.persist_spawn_messages_with_unpersisted_prefix(
            session_id, messages, prefix_len, 0, compacted,
        )
        .await
    }

    async fn persist_spawn_messages_with_unpersisted_prefix(
        &self,
        session_id: Option<&str>,
        messages: &[Message],
        prefix_len: usize,
        unpersisted_prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SpawnError> {
        let (Some(store), Some(session_id)) = (&self.session_store, session_id) else {
            return Ok(());
        };
        let (to_persist, persisted_prefix_len) = if compacted || unpersisted_prefix_len == 0 {
            (messages, prefix_len)
        } else {
            let skip = unpersisted_prefix_len.min(messages.len());
            (&messages[skip..], prefix_len.saturating_sub(skip))
        };
        let id = session_id.to_owned();
        let to_persist = to_persist.to_vec();
        with_session_store(store, move |guard| {
            guard.append_turn_messages(&id, &to_persist, persisted_prefix_len, compacted)
        })
        .await
        .map_err(|err| SpawnError::SessionError(err.to_string()))
    }

    async fn persist_completed_spawn(
        &self,
        session_id: Option<&str>,
        messages: &[Message],
        is_new_session: bool,
        prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SpawnError> {
        let unpersisted_prefix_len = if is_new_session { prefix_len } else { 0 };
        self.persist_spawn_messages_with_unpersisted_prefix(
            session_id,
            messages,
            prefix_len,
            unpersisted_prefix_len,
            compacted,
        )
        .await
    }

    async fn run_subagent_stop_for_spec(
        &self,
        spec: &SpawnSpec,
        session_id: Option<&str>,
        last_assistant_message: Option<String>,
    ) {
        if !spec.fire_hooks {
            return;
        }
        let effective_trust = spec.trusted.or(self.trusted);
        let hook_session_id = session_id
            .or(spec.session_id.as_deref())
            .or(self.session_id.as_deref());
        self.run_subagent_stop_hook(
            &spec.cwd,
            effective_trust,
            hook_session_id,
            last_assistant_message,
        )
        .await;
    }

    async fn run_subagent_stop_hook(
        &self,
        cwd: &Path,
        trusted: Option<bool>,
        session_id: Option<&str>,
        last_assistant_message: Option<String>,
    ) {
        if !self.hooks.has_hooks_for(HookEvent::SubagentStop) {
            return;
        }
        _ = self
            .hooks
            .run(
                &HookInput::subagent_stop(cwd)
                    .with_trusted(trusted)
                    .with_session_id(session_id.map(str::to_owned))
                    .with_last_assistant_message(last_assistant_message),
            )
            .await;
    }

    fn format_agent_error(
        &self,
        err: String,
        has_completed_turn: bool,
        resolution: &ModelResolution,
        provider_wire: Option<&str>,
    ) -> String {
        if has_completed_turn {
            return err;
        }
        match raw_model_fallback_note(resolution, provider_wire, self.model_resolver.as_deref()) {
            Some(note) => format!("{err}\n{note}"),
            None => err,
        }
    }

    fn configured_model_keys(&self) -> Vec<(String, String)> {
        self.model_resolver
            .as_ref()
            .map(|resolver| resolver.configured_model_keys())
            .unwrap_or_default()
    }

    fn default_model_summary(&self) -> DefaultModelSummary {
        self.model_resolver
            .as_ref()
            .and_then(|resolver| resolver.default_model_summary())
            .unwrap_or_else(|| DefaultModelSummary {
                model_key: None,
                model: self.default_model.clone(),
                provider: None,
            })
    }

    fn resolve_model_target(&self, spec: &SpawnSpec) -> Result<ResolvedModelTarget, SpawnError> {
        let profile = spec.profile.as_deref();
        let model = spec.model.as_deref();
        let reasoning_effort = spec.reasoning_effort;
        if let Some(resolver) = &self.model_resolver {
            return resolver.resolve(profile, model, reasoning_effort);
        }

        let mut resolved_model = model;
        let mut resolved_effort = reasoning_effort;

        if model.is_none()
            && let Some(profile_name) = profile
        {
            let agent_profile = self
                .profiles
                .get(profile_name)
                .ok_or_else(|| SpawnError::UnknownProfile(profile_name.to_owned()))?;
            resolved_model = agent_profile.model.as_deref();
            resolved_effort = reasoning_effort.or(agent_profile.reasoning_effort);
        }

        Ok(ResolvedModelTarget {
            wire: Arc::clone(&self.wire),
            model: resolved_model.map_or_else(|| self.default_model.clone(), str::to_owned),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: self.default_context_window,
            max_output_tokens: self.default_max_output_tokens,
            reasoning_effort: resolved_effort.or(self.default_reasoning_effort),
            server_tools: self.default_server_tools.clone(),
            extra_body: self.default_extra_body.clone(),
            catalog_model: None,
            resolution: ModelResolution::without_resolver(resolved_model),
        })
    }

    async fn resolve_session_id_guarded(
        &self,
        persistence: &SpawnPersistence,
        prompt: &str,
        model: &str,
        cwd: &Path,
        session_guard: Option<&SpawnSessionGuard>,
    ) -> Result<Option<String>, SpawnError> {
        if matches!(persistence, SpawnPersistence::Ephemeral) {
            return Ok(None);
        }
        let Some(store) = &self.session_store else {
            return Err(SpawnError::SessionError(
                "no session store attached to spawner".to_owned(),
            ));
        };
        let persistence = persistence.clone();
        let prompt = prompt.to_owned();
        let model = model.to_owned();
        let cwd = cwd.to_path_buf();
        let state = session_guard.map(|g| Arc::clone(&g.state));

        with_session_store(store, move |guard| {
            if state.as_ref().is_some_and(|s| lock_unpoisoned(s).cancelled) {
                return Err(SpawnError::AgentError("spawn cancelled".to_owned()));
            }
            let resolved =
                resolve_persisted_session_in_store(guard, &persistence, &prompt, &model, &cwd)?;
            if matches!(persistence, SpawnPersistence::PersistNew { .. })
                && let Some(ref id) = resolved
                && let Some(ref state_mutex) = state
            {
                let mut state = lock_unpoisoned(state_mutex);
                if state.cancelled {
                    drop(state);
                    _ = guard.delete_session(id);
                    return Err(SpawnError::AgentError("spawn cancelled".to_owned()));
                }
                state.created_session_id = Some(id.clone());
            }
            Ok(resolved)
        })
        .await
    }

    fn resolve_session_id_sync(
        &self,
        persistence: &SpawnPersistence,
        prompt: &str,
        model: &str,
        cwd: &Path,
    ) -> Result<Option<String>, SpawnError> {
        if matches!(persistence, SpawnPersistence::Ephemeral) {
            return Ok(None);
        }
        let Some(store) = &self.session_store else {
            return Err(SpawnError::SessionError(
                "no session store attached to spawner".to_owned(),
            ));
        };
        let guard = lock_unpoisoned(store);
        resolve_persisted_session_in_store(&guard, persistence, prompt, model, cwd)
    }

    fn build_agent_config(&self, spec: &SpawnSpec, target: &ResolvedModelTarget) -> AgentConfig {
        let is_fork = matches!(spec.context, SpawnContext::Fork(_));
        let mut config = AgentConfig::new(target.model.clone());
        config.provider.clone_from(&target.provider);
        config.agent_profile = spec
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        config.pricing = target.pricing;
        config.context_window = target.context_window;
        config.max_output_tokens = target.max_output_tokens;
        config.reasoning_effort = target.reasoning_effort;
        config.server_tools.clone_from(&target.server_tools);
        config.extra_body.clone_from(&target.extra_body);
        let cwd = spec.cwd.to_string_lossy();
        let vars = [("cwd", cwd.as_ref()), ("model", target.model.as_str())];
        config.system = spec
            .system_prompt
            .as_deref()
            .map(|prompt| render_template(prompt, &vars))
            .or_else(|| is_fork.then(|| self.default_system.clone()).flatten());
        config.pinned_context.clone_from(&spec.pinned_context);
        config.max_turns = spec.max_turns.or(self.default_max_turns);
        config.max_stop_blocks = spec.max_stop_blocks.unwrap_or(self.default_max_stop_blocks);
        config.max_parallel_tool_calls = self.default_max_parallel_tool_calls;
        config.compaction = self.default_compaction.clone();
        if spec.lifecycle == SpawnLifecycle::OneShot {
            config.compaction.enabled = false;
        }
        config
    }

    fn build_child_registry(&self, spec: &SpawnSpec, read_only: bool) -> Arc<ToolRegistry> {
        let allowed_tools = spec.allowed_tools.as_deref();
        let mut child = filter_tool_registry(&self.tools, allowed_tools, read_only);

        if spec.lifecycle == SpawnLifecycle::Persistent {
            if child.get(SEND_MESSAGE_TOOL_NAME).is_none()
                && allowed_tools
                    .is_none_or(|list| list.iter().any(|name| name == SEND_MESSAGE_TOOL_NAME))
                && let Some(tool) = self.tools.get(SEND_MESSAGE_TOOL_NAME)
            {
                child.register_read_only_exempt(tool);
            }
        } else if !self.send_message_rebound {
            _ = child.remove(SEND_MESSAGE_TOOL_NAME);
        }

        if child.get(INVOKE_SUBAGENT_TOOL_NAME).is_some() {
            let mut child_spawner = self
                .clone()
                .with_depth(self.current_depth + 1)
                .with_max_depth(spec.max_depth.unwrap_or(self.default_max_depth));
            child_spawner.tools = Arc::new(child.clone());
            child_spawner.send_message_rebound = false;
            let child_tool = match self.team.as_ref().and_then(Weak::upgrade) {
                Some(team) => InvokeSubagentTool::with_team(child_spawner, team),
                None => InvokeSubagentTool::new(child_spawner),
            };
            child.register(Arc::new(child_tool));
        }

        Arc::new(child)
    }

    fn attachment_resolver_for(
        &self,
        target: &ResolvedModelTarget,
    ) -> Option<Arc<AttachmentResolver>> {
        let resolver = self.attachment_resolver.as_ref()?;
        if target.catalog_model.is_none()
            && (target.model == resolver.model().id
                || (self.model_resolver.is_none() && target.model == self.default_model))
        {
            return Some(Arc::clone(resolver));
        }
        resolver
            .for_optional_model(target.catalog_model.as_ref())
            .map(Arc::new)
    }
}

impl SpawnRun {
    fn start(
        agent: &Agent,
        target: ResolvedModelTarget,
        mut messages: Vec<Message>,
        prompt: String,
        options: RunOptions,
    ) -> Self {
        log_raw_model_fallback(&target.resolution, target.provider.as_deref(), "subagent");
        messages.push(Message::user(prompt));
        Self {
            stream: agent.run(messages, options),
            session_id: agent.session().map(|(_, id)| id.to_owned()),
            model: target.display_model().to_owned(),
            pricing: target.pricing,
            provider: target.provider,
            resolution: target.resolution,
        }
    }
}

struct SpawnStreamStep {
    outcome: SpawnStreamOutcome,
    compacted: bool,
}

enum SpawnStreamOutcome {
    Done {
        model: String,
        reason: AgentStopReason,
        turns: usize,
        usage: Usage,
        messages: Vec<Message>,
        fallback_text: String,
    },
    Failed(String),
    UnexpectedEnd,
}

async fn drive_spawn_stream(
    spawner: &AgentSpawner,
    run: &mut SpawnRun,
    prior_turn_completed: bool,
    progress: &mut Option<SubagentProgressTracker>,
    is_cancelled: impl Fn() -> bool,
    mut on_event: impl FnMut(&AgentEvent, &mut Option<SubagentProgressTracker>),
) -> SpawnStreamStep {
    let mut usage = Usage::default();
    let mut has_completed_turn = prior_turn_completed;
    let mut fallback_text = String::new();
    let mut compacted = false;

    while let Some(event) = next_event_with_progress(&mut run.stream, progress.as_mut()).await {
        let event = match event {
            AgentEvent::Error(err) if !is_cancelled() => {
                AgentEvent::Error(spawner.format_agent_error(
                    err,
                    has_completed_turn,
                    &run.resolution,
                    run.provider.as_deref(),
                ))
            }
            other => other,
        };
        on_event(&event, progress);

        match event {
            AgentEvent::TextDelta(delta) => fallback_text.push_str(&delta),

            AgentEvent::TurnUsage(turn_usage) => {
                usage += turn_usage;
                has_completed_turn = true;
            }

            AgentEvent::ToolResult { .. } => has_completed_turn = true,

            AgentEvent::Compacted { .. } => compacted = true,

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                return SpawnStreamStep {
                    outcome: SpawnStreamOutcome::Done {
                        model: run.model.clone(),
                        reason,
                        turns,
                        usage,
                        messages,
                        fallback_text,
                    },
                    compacted,
                };
            }

            AgentEvent::PromptRejected { reason } => {
                return SpawnStreamStep {
                    outcome: SpawnStreamOutcome::Failed(format!("Blocked by hook: {reason}")),
                    compacted,
                };
            }

            AgentEvent::Error(err) => {
                return SpawnStreamStep {
                    outcome: SpawnStreamOutcome::Failed(err),
                    compacted,
                };
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCallStart { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ServerToolUse { .. }
            | AgentEvent::ServerToolResult { .. }
            | AgentEvent::Citation(_)
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_) => {}
        }
    }

    SpawnStreamStep {
        outcome: SpawnStreamOutcome::UnexpectedEnd,
        compacted,
    }
}

fn format_fork_tool_restriction_notice(
    parent_tools: &ToolRegistry,
    child_tools: &ToolRegistry,
    child_read_only: bool,
) -> Option<String> {
    let child_names: HashSet<_> = child_tools
        .available_specs_for_mode(false)
        .map(|spec| spec.name)
        .collect();
    let mut removed_eager = Vec::new();
    let mut removed_deferred = Vec::new();
    for spec in parent_tools.available_specs_for_mode(false) {
        if child_names.contains(&spec.name) {
            continue;
        }
        if spec.deferred {
            removed_deferred.push(spec.name);
        } else {
            removed_eager.push(spec.name);
        }
    }

    let total_removed = removed_eager.len() + removed_deferred.len();
    if total_removed == 0 {
        return None;
    }

    if child_names.is_empty() {
        return Some(
            indoc! {"
                ## Tool Restrictions

                No tools are enabled in this forked session. Answer directly from the conversation context without attempting to invoke tools."
            }
            .to_owned(),
        );
    }

    let mut listed: Vec<String> = removed_eager
        .into_iter()
        .chain(removed_deferred)
        .take(MAX_FORK_REMOVED_TOOLS)
        .map(|name| format!("`{name}`"))
        .collect();
    if total_removed > MAX_FORK_REMOVED_TOOLS {
        let remaining = total_removed - MAX_FORK_REMOVED_TOOLS;
        listed.push(format!("... ({remaining} more)"));
    }
    let unavailable = listed.join(", ");
    let lead = if child_read_only {
        "This is a read-only forked session."
    } else {
        "This forked session has a restricted tool set."
    };

    Some(formatdoc! {"
        ## Tool Restrictions

        {lead} Tools from the parent conversation that are unavailable here: {unavailable}. Do not attempt to call them or claim they are available."
    })
}

fn fork_session_in_store(
    guard: &SessionStore,
    source_id: &str,
    at: ForkPoint,
    title: Option<&str>,
) -> Result<ForkedSession, SpawnError> {
    let record = guard
        .fork_session_with_title(source_id, at, title)
        .map_err(|err| SpawnError::SessionError(err.to_string()))?;
    let messages = guard
        .load_hydrated_active_messages(&record.id)
        .map_err(|err| SpawnError::SessionError(err.to_string()))?;
    Ok(ForkedSession { record, messages })
}

fn resolve_persisted_session_in_store(
    guard: &SessionStore,
    persistence: &SpawnPersistence,
    prompt: &str,
    model: &str,
    cwd: &Path,
) -> Result<Option<String>, SpawnError> {
    match persistence {
        SpawnPersistence::Ephemeral => Ok(None),

        SpawnPersistence::PersistNew {
            parent_session_id,
            title,
        } => {
            let id = generate_session_id();
            let title = title.clone().unwrap_or_else(|| derive_spawn_title(prompt));
            let working_dir = cwd.to_string_lossy();
            match parent_session_id.as_deref() {
                Some(parent_id) => guard
                    .create_child_session(&id, &title, model, &working_dir, parent_id)
                    .map_err(|err| SpawnError::SessionError(err.to_string()))?,
                None => guard
                    .create_session(&id, &title, model, &working_dir)
                    .map_err(|err| SpawnError::SessionError(err.to_string()))?,
            };
            Ok(Some(id))
        }

        SpawnPersistence::AttachSession(session_id) => {
            let exists = guard
                .get_session(session_id)
                .map_err(|err| SpawnError::SessionError(err.to_string()))?
                .is_some();
            if !exists {
                return Err(SpawnError::SessionError(
                    SessionError::NotFound {
                        id: session_id.clone(),
                    }
                    .to_string(),
                ));
            }
            Ok(Some(session_id.clone()))
        }
    }
}

#[derive(Default)]
struct SpawnSessionState {
    cancelled: bool,
    created_session_id: Option<String>,
}

/// Cancels an in-flight `PersistNew` session creation and removes an already-inserted session row
/// on drop unless disarmed after commit.
struct SpawnSessionGuard {
    store: Option<Arc<Mutex<SessionStore>>>,
    state: Arc<Mutex<SpawnSessionState>>,
    armed: bool,
}

impl SpawnSessionGuard {
    fn new(store: Option<Arc<Mutex<SessionStore>>>) -> Self {
        Self {
            store,
            state: Arc::new(Mutex::new(SpawnSessionState::default())),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn cancel_and_take_created_id(&self) -> Option<String> {
        let mut state = lock_unpoisoned(&self.state);
        state.cancelled = true;
        state.created_session_id.take()
    }

    async fn cleanup_now(&mut self) {
        self.armed = false;
        let id = self.cancel_and_take_created_id();
        if let (Some(store), Some(id)) = (self.store.take(), id) {
            _ = with_session_store(&store, move |guard| guard.delete_session(&id)).await;
        }
    }
}

impl Drop for SpawnSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let id = self.cancel_and_take_created_id();
        if let (Some(store), Some(id)) = (self.store.take(), id) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                _ = handle.spawn_blocking(move || {
                    _ = lock_unpoisoned(&store).delete_session(&id);
                });
            } else {
                _ = lock_unpoisoned(&store).delete_session(&id);
            }
        }
    }
}

fn extract_final_assistant_text(messages: &[Message]) -> Option<String> {
    let assistant = messages.iter().rev().find(|m| m.role == Role::Assistant)?;
    let parts: Vec<&str> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Some(parts.join("\n"))
}

fn generate_subagent_id() -> String {
    let id = SUBAGENT_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("subagent-{id}")
}

fn derive_spawn_title(prompt: &str) -> String {
    ox_protocol::display::sanitize_single_line_checked(prompt, MAX_SPAWN_TITLE_CHARS)
        .0
        .unwrap_or_else(|| DEFAULT_SESSION_TITLE.to_owned())
}

#[cfg(test)]
mod tests;
