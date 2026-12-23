//! Unified subagent spawning (`Agent` + [`SpawnSpec`]) and the `invoke_subagent` tool.

mod resolver;
mod spec;
pub mod team;
mod tool;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use futures_util::StreamExt as _;
use ox_sys::sync::{lock_unpoisoned, read_unpoisoned};

use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentEventStream, DEFAULT_MAX_STOP_BLOCKS, PermissionHandler,
    RunOptions,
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
use crate::plugin::PluginManager;
use crate::session::{ForkPoint, SessionError, SessionStore, generate_session_id};
use crate::skills::SkillRegistry;
use crate::tools::{ToolContext, ToolProgressSink, ToolRegistry};

pub use self::resolver::{ConfigModelResolver, ModelResolver, ResolvedModelTarget};
pub use self::spec::{
    DEFAULT_MAX_DEPTH, ForkedSession, SpawnContext, SpawnError, SpawnLifecycle, SpawnPersistence,
    SpawnResult, SpawnRun, SpawnSpec,
};
pub use self::team::{TeamEvent, TeamHandle, TeamSpawnOptions, TeammateSnapshot, TeammateState};
pub use self::tool::{INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool};

const MAX_SPAWN_TITLE_CHARS: usize = 80;
const DEFAULT_PROGRESS_THROTTLE: Duration = Duration::from_millis(150);
const MAX_PROGRESS_DETAIL_CHARS: usize = 36;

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
    };

    for tool_spec in tools.specs() {
        if read_only && !tool_spec.read_only {
            continue;
        }
        if let Some(allowed) = &allowed_set
            && !allowed.contains(tool_spec.name.as_str())
        {
            continue;
        }
        if let Some(tool) = tools.get(&tool_spec.name) {
            filtered.register(tool);
        }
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
    default_system: Option<String>,
    default_max_turns: Option<usize>,
    default_max_stop_blocks: usize,
    default_max_depth: usize,
    default_compaction: CompactionConfig,
    current_depth: usize,
    hooks: HookRunner,
    skills: Arc<SkillRegistry>,
    plugins: Option<Arc<PluginManager>>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Option<Arc<RwLock<SessionMode>>>,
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
            default_system: None,
            default_max_turns: None,
            default_max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
            default_max_depth: DEFAULT_MAX_DEPTH,
            default_compaction: CompactionConfig::default(),
            current_depth: 0,
            hooks: HookRunner::default(),
            skills: Arc::new(SkillRegistry::new()),
            plugins: None,
            attachment_resolver: None,
            permission_handler: None,
            session_mode: None,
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
    /// skills, attachment resolver, and session store from `agent`.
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
        .with_hooks(agent.hooks().clone())
        .with_skills(Arc::clone(agent.skills()));

        spawner.default_context_window = config.context_window;
        spawner.default_max_output_tokens = config.max_output_tokens;
        spawner.default_reasoning_effort = config.reasoning_effort;
        spawner.default_compaction = config.compaction.clone();
        spawner.plugins = agent.plugins().cloned();
        spawner.attachment_resolver = agent.attachment_resolver().cloned();
        spawner.permission_handler = agent.permission_handler().cloned();
        spawner.session_mode = Some(agent.session_mode_handle());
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

    /// Attaches a [`SkillRegistry`] for always-active and pinned skills in spawned agents.
    #[must_use]
    pub fn with_skills(mut self, skills: Arc<SkillRegistry>) -> Self {
        self.skills = skills;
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
        spec: SpawnSpec,
        options: RunOptions,
        progress: Option<ToolProgressSink>,
    ) -> Result<SpawnResult, SpawnError> {
        let subagent_cwd = spec.cwd.clone();
        let effective_trust = spec.trusted.or(self.trusted);
        let spec_session_id = spec.session_id.clone();
        let lifecycle = spec.lifecycle;
        let fire_hooks = spec.fire_hooks;
        let is_new_session = matches!(spec.persistence, SpawnPersistence::PersistNew { .. });
        let prefix_len = match &spec.context {
            SpawnContext::Fresh => 0,
            SpawnContext::Fork(history) => history.len(),
        };

        let SpawnRun {
            mut stream,
            session_id,
            ..
        } = self.spawn_stream(spec, options)?;

        let mut progress = progress.map(SubagentProgressTracker::started);

        let mut usage = Usage::default();
        let mut fallback_text = String::new();
        let mut compacted = false;
        let mut outcome = Err(SpawnError::UnexpectedEnd);

        while let Some(event) = next_event_with_progress(&mut stream, progress.as_mut()).await {
            if let Some(tracker) = &mut progress {
                tracker.observe(&event);
            }

            match event {
                AgentEvent::TextDelta(delta) => fallback_text.push_str(&delta),

                AgentEvent::TurnUsage(turn_usage) => usage += turn_usage,

                AgentEvent::Compacted { .. } => compacted = true,

                AgentEvent::Done {
                    reason,
                    turns,
                    messages,
                } => {
                    outcome = self
                        .persist_completed_spawn(
                            session_id.as_deref(),
                            &messages,
                            is_new_session,
                            prefix_len,
                            compacted,
                        )
                        .map(|()| SpawnResult {
                            text: extract_final_assistant_text(&messages).unwrap_or(fallback_text),
                            usage,
                            turns,
                            stop_reason: reason,
                            messages: match lifecycle {
                                SpawnLifecycle::OneShot => Vec::new(),
                                SpawnLifecycle::Persistent => messages,
                            },
                            session_id: session_id.clone(),
                        });
                    break;
                }

                AgentEvent::PromptRejected { reason } => {
                    outcome = Err(SpawnError::AgentError(format!("Blocked by hook: {reason}")));
                    break;
                }

                AgentEvent::Error(err) => {
                    outcome = Err(SpawnError::AgentError(err));
                    break;
                }

                AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolCallStart { .. }
                | AgentEvent::ToolProgress { .. }
                | AgentEvent::ToolResult { .. }
                | AgentEvent::SteeringInjected { .. }
                | AgentEvent::SteeringRejected { .. }
                | AgentEvent::Compacting { .. }
                | AgentEvent::CompactionFailed { .. }
                | AgentEvent::CompactionWarning(_)
                | AgentEvent::SessionModeChanged(_) => {}
            }
        }

        if fire_hooks {
            let last_assistant_message = outcome
                .as_ref()
                .ok()
                .filter(|result| !result.text.is_empty())
                .map(|result| result.text.clone());
            let hook_session_id = session_id
                .as_deref()
                .or(spec_session_id.as_deref())
                .or(self.session_id.as_deref());
            self.run_subagent_stop_hook(
                &subagent_cwd,
                effective_trust,
                hook_session_id,
                last_assistant_message,
            )
            .await;
        }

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
        spec: SpawnSpec,
        options: RunOptions,
    ) -> Result<SpawnRun, SpawnError> {
        let max_depth = spec.max_depth.unwrap_or(self.default_max_depth);
        if self.current_depth >= max_depth {
            return Err(SpawnError::MaxDepthExceeded {
                depth: self.current_depth,
                max_depth,
            });
        }

        let target = self.resolve_model_target(
            spec.profile.as_deref(),
            spec.model.as_deref(),
            spec.reasoning_effort,
        )?;

        let resolved_model_display = target.display_model().to_owned();
        let config = self.build_agent_config(&spec, &target);

        let persisted_session_id =
            self.resolve_session_id(&spec.persistence, &spec.prompt, &target.model, &spec.cwd)?;
        let effective_session_id = persisted_session_id
            .clone()
            .or(spec.session_id)
            .or_else(|| self.session_id.clone());
        let agent_id = spec.agent_id.unwrap_or_else(generate_subagent_id);

        let effective_mode = self
            .session_mode
            .as_ref()
            .map_or_else(SessionMode::default, |handle| *read_unpoisoned(handle));
        let child_read_only = spec.read_only
            || (spec.lifecycle != SpawnLifecycle::Persistent
                && effective_mode == SessionMode::Plan);
        let child_tools = self.build_child_registry(
            spec.allowed_tools.as_deref(),
            child_read_only,
            spec.lifecycle == SpawnLifecycle::Persistent,
            max_depth,
        );
        let mut tool_ctx = ToolContext::new(spec.cwd).with_agent_id(agent_id);
        let effective_trust = spec.trusted.or(self.trusted);
        if let Some(trusted) = effective_trust {
            tool_ctx = tool_ctx.with_trusted(trusted);
        }
        if let Some(session_id) = effective_session_id {
            tool_ctx = tool_ctx.with_session_id(session_id);
        }

        let mut agent = Agent::new(target.wire, child_tools, tool_ctx, config)
            .with_skills(Arc::clone(&self.skills));
        if let Some(handle) = &self.session_mode {
            agent = agent.with_session_mode_handle(Arc::clone(handle));
        }
        if spec.fire_hooks {
            agent = agent.with_hooks(self.hooks.clone());
        }
        if let Some(plugins) = &self.plugins {
            agent = agent.with_plugins(Arc::clone(plugins));
        }
        if let (Some(store), Some(id)) = (&self.session_store, &persisted_session_id) {
            agent = agent
                .with_session(Arc::clone(store), id.clone())
                .without_steering_persistence();
        }
        if let Some(resolver) = &self.attachment_resolver {
            if let Some(model) = target.catalog_model {
                agent = agent.with_attachment_resolver(Arc::new(resolver.with_model(model)));
            } else if target.model == resolver.model().id
                || (self.model_resolver.is_none() && target.model == self.default_model)
            {
                agent = agent.with_attachment_resolver(Arc::clone(resolver));
            } else if let Some(fallback) = resolver.for_optional_model(None) {
                agent = agent.with_attachment_resolver(Arc::new(fallback));
            }
        }
        if let Some(handler) = &self.permission_handler {
            agent = agent.with_permission_handler(Arc::clone(handler));
        }

        let mut messages = match spec.context {
            SpawnContext::Fresh => Vec::new(),
            SpawnContext::Fork(history) => history,
        };
        messages.push(Message::user(spec.prompt));

        let stream = agent.run(messages, options);
        Ok(SpawnRun {
            stream,
            session_id: persisted_session_id,
            model: resolved_model_display,
        })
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
        let store = lock_unpoisoned(store);
        let record = store
            .fork_session_with_title(source_id, at, title)
            .map_err(|err| SpawnError::SessionError(err.to_string()))?;
        let messages = store
            .load_hydrated_active_messages(&record.id)
            .map_err(|err| SpawnError::SessionError(err.to_string()))?;
        Ok(ForkedSession { record, messages })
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

    fn persist_completed_spawn(
        &self,
        session_id: Option<&str>,
        messages: &[Message],
        is_new_session: bool,
        prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SpawnError> {
        let (to_persist, persisted_prefix_len) = if is_new_session && !compacted {
            let skip = prefix_len.min(messages.len());
            (&messages[skip..], 0)
        } else {
            (messages, prefix_len)
        };
        self.persist_spawn_messages_with_compaction(
            session_id,
            to_persist,
            persisted_prefix_len,
            compacted,
        )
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

    fn resolve_model_target(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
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
            catalog_model: None,
        })
    }

    fn resolve_session_id(
        &self,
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
                let Some(store) = &self.session_store else {
                    return Err(SpawnError::SessionError(
                        "no session store attached to spawner".to_owned(),
                    ));
                };
                let id = generate_session_id();
                let title = title.clone().unwrap_or_else(|| derive_spawn_title(prompt));
                let working_dir = cwd.to_string_lossy();
                let store = lock_unpoisoned(store);
                match parent_session_id.as_deref() {
                    Some(parent_id) => store
                        .create_child_session(&id, &title, model, &working_dir, parent_id)
                        .map_err(|err| SpawnError::SessionError(err.to_string()))?,
                    None => store
                        .create_session(&id, &title, model, &working_dir)
                        .map_err(|err| SpawnError::SessionError(err.to_string()))?,
                };
                Ok(Some(id))
            }

            SpawnPersistence::AttachSession(session_id) => {
                let Some(store) = &self.session_store else {
                    return Err(SpawnError::SessionError(
                        "no session store attached to spawner".to_owned(),
                    ));
                };
                let store = lock_unpoisoned(store);
                let exists = store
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

    fn build_agent_config(&self, spec: &SpawnSpec, target: &ResolvedModelTarget) -> AgentConfig {
        let is_fork = matches!(spec.context, SpawnContext::Fork(_));
        let mut config = AgentConfig::new(target.model.clone());
        config.provider.clone_from(&target.provider);
        config.pricing = target.pricing;
        config.context_window = target.context_window;
        config.max_output_tokens = target.max_output_tokens;
        config.reasoning_effort = target.reasoning_effort;
        config.system = spec
            .system_prompt
            .clone()
            .or_else(|| is_fork.then(|| self.default_system.clone()).flatten());
        config.pinned_skills.clone_from(&spec.pinned_skills);
        config.max_turns = spec.max_turns.or(self.default_max_turns);
        config.max_stop_blocks = spec.max_stop_blocks.unwrap_or(self.default_max_stop_blocks);
        config.compaction = self.default_compaction.clone();
        if spec.lifecycle == SpawnLifecycle::OneShot {
            config.compaction.enabled = false;
        }
        config
    }

    fn build_child_registry(
        &self,
        allowed_tools: Option<&[String]>,
        read_only: bool,
        keep_send_message: bool,
        max_depth: usize,
    ) -> Arc<ToolRegistry> {
        let mut child = filter_tool_registry(&self.tools, allowed_tools, read_only);

        if keep_send_message {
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
                .with_max_depth(max_depth);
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
}

fn extract_final_assistant_text(messages: &[Message]) -> Option<String> {
    let assistant = messages.iter().rev().find(|m| m.role == Role::Assistant)?;
    let parts: Vec<&str> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.is_empty() => Some(text.as_str()),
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
        .unwrap_or_else(|| "Untitled".to_owned())
}

async fn next_event_with_progress(
    stream: &mut AgentEventStream,
    progress: Option<&mut SubagentProgressTracker>,
) -> Option<AgentEvent> {
    let Some(progress) = progress else {
        return stream.next().await;
    };
    loop {
        if let Some(deadline) = progress.next_flush_deadline() {
            tokio::select! {
                biased;
                event = stream.next() => return event,
                () = tokio::time::sleep_until(deadline) => progress.flush_pending(),
            }
        } else {
            return stream.next().await;
        }
    }
}

struct PendingProgress {
    detail: String,
    deadline: tokio::time::Instant,
}

struct SubagentProgressTracker {
    sink: ToolProgressSink,
    throttle: Duration,
    turn: usize,
    in_flight_tools: usize,
    awaiting_next_turn: bool,
    last_emitted: Option<String>,
    last_emitted_at: Option<tokio::time::Instant>,
    pending: Option<PendingProgress>,
}

impl SubagentProgressTracker {
    fn started(sink: ToolProgressSink) -> Self {
        let mut tracker = Self::new(sink);
        tracker.emit_initial();
        tracker
    }

    fn new(sink: ToolProgressSink) -> Self {
        Self::with_throttle(sink, DEFAULT_PROGRESS_THROTTLE)
    }

    fn with_throttle(sink: ToolProgressSink, throttle: Duration) -> Self {
        Self {
            sink,
            throttle,
            turn: 1,
            in_flight_tools: 0,
            awaiting_next_turn: false,
            last_emitted: None,
            last_emitted_at: None,
            pending: None,
        }
    }

    fn emit_initial(&mut self) {
        self.record(format_progress_detail(self.turn, "thinking"));
    }

    fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ThinkingDelta(text) if !text.is_empty() => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "thinking"));
            }

            AgentEvent::TextDelta(text) if !text.is_empty() => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "responding"));
            }

            AgentEvent::TurnUsage(_) => {
                if self.awaiting_next_turn {
                    self.turn += 1;
                } else {
                    self.awaiting_next_turn = true;
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                // Keep `awaiting_next_turn` unchanged so multi-tool batches stay on the same turn.
                self.in_flight_tools += 1;
                let tool_name = ox_protocol::display::sanitize_single_line(name)
                    .unwrap_or_else(|| "tool".to_owned());
                self.record(format_progress_detail(self.turn, &tool_name));
            }

            AgentEvent::ToolResult { .. } => {
                self.in_flight_tools = self.in_flight_tools.saturating_sub(1);
                if self.in_flight_tools == 0 {
                    self.awaiting_next_turn = true;
                    self.schedule_trailing(format_progress_detail(self.turn + 1, "thinking"));
                }
            }

            AgentEvent::Compacting { .. } => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "compacting"));
            }

            AgentEvent::Done { .. } | AgentEvent::Error(_) | AgentEvent::PromptRejected { .. } => {
                self.cancel_pending();
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::TextDelta(_)
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_) => {}
        }
    }

    fn next_flush_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    fn flush_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.emit(pending.detail, tokio::time::Instant::now());
        }
    }

    fn cancel_pending(&mut self) {
        self.pending = None;
    }

    const fn advance_turn_if_awaiting(&mut self) {
        if self.awaiting_next_turn {
            self.turn += 1;
            self.awaiting_next_turn = false;
        }
    }

    fn record(&mut self, detail: String) {
        if self.last_emitted.as_deref() == Some(detail.as_str()) {
            self.pending = None;
            return;
        }
        let now = tokio::time::Instant::now();
        match self.last_emitted_at {
            Some(at) if now.saturating_duration_since(at) < self.throttle => {
                self.pending = Some(PendingProgress {
                    detail,
                    deadline: at + self.throttle,
                });
            }
            _ => {
                self.emit(detail, now);
                self.pending = None;
            }
        }
    }

    fn schedule_trailing(&mut self, detail: String) {
        if self.last_emitted.as_deref() == Some(detail.as_str()) {
            self.pending = None;
            return;
        }
        let deadline = tokio::time::Instant::now() + self.throttle;
        self.pending = Some(PendingProgress { detail, deadline });
    }

    fn emit(&mut self, detail: String, now: tokio::time::Instant) {
        self.sink.report(&detail);
        self.last_emitted = Some(detail);
        self.last_emitted_at = Some(now);
    }
}

fn format_progress_detail(turn: usize, activity: &str) -> String {
    let raw = format!("turn {turn} · {activity}");
    ox_protocol::display::sanitize_single_line_checked(&raw, MAX_PROGRESS_DETAIL_CHARS)
        .0
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
