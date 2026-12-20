//! Unified subagent spawning (`Agent` + [`SpawnSpec`]) and the `invoke_subagent` tool.

mod resolver;
pub mod team;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentEventStream, AgentStopReason, DEFAULT_MAX_STOP_BLOCKS,
    PermissionHandler, ROOT_AGENT_ID, RunOptions,
};
use crate::attachments::AttachmentResolver;
use crate::client::{ReasoningEffort, Usage, Wire};
use crate::config::{AgentProfile, CompactionConfig};
use crate::hooks::{HookEvent, HookInput, HookRunner};
use crate::mailbox::{ROOT_PEER_ID, SEND_MESSAGE_TOOL_NAME};
use crate::message::{ContentBlock, Message, Role, ToolSpec};
use crate::permissions::SessionMode;
use crate::plugin::PluginManager;
use crate::session::{ForkPoint, SessionError, SessionRecord, SessionStore, generate_session_id};
use crate::skills::SkillRegistry;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

pub use self::resolver::{ConfigModelResolver, ModelResolver, ResolvedModelTarget};
pub use self::team::{TeamEvent, TeamHandle, TeamSpawnOptions, TeammateSnapshot, TeammateState};

const MAX_SPAWN_TITLE_CHARS: usize = 80;

static SUBAGENT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Default maximum nesting depth for subagent delegation.
pub const DEFAULT_MAX_DEPTH: usize = 3;

/// Tool name registered by [`InvokeSubagentTool`].
pub const INVOKE_SUBAGENT_TOOL_NAME: &str = "invoke_subagent";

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

/// Initial conversation context for a spawned [`Agent`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum SpawnContext {
    /// Start with a clean conversation containing only the spawn prompt.
    #[default]
    Fresh,
    /// Continue from an existing message history with the spawn prompt appended.
    Fork(Vec<Message>),
}

/// Lifecycle policy for a spawned [`Agent`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SpawnLifecycle {
    /// Run to completion and return the final output.
    #[default]
    OneShot,
    /// Run to completion and preserve the full message history for follow-up turns.
    Persistent,
}

/// Persistence policy for a spawned [`Agent`] run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum SpawnPersistence {
    /// Run in memory without writing to any [`SessionStore`].
    #[default]
    Ephemeral,
    /// Create a new persisted session, optionally linked under `parent_session_id`.
    PersistNew {
        /// Parent session identifier for lineage tracking, if any.
        parent_session_id: Option<String>,
        /// Optional session title. Defaults to a concise summary of the spawn prompt.
        title: Option<String>,
    },
    /// Append new messages from this run to an existing persisted session.
    AttachSession(String),
}

/// Specification describing how to spawn an [`Agent`] for a delegated task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// User prompt that starts the spawned agent's run.
    pub prompt: String,
    /// Whether the subagent starts with an empty history or forks the parent conversation.
    pub context: SpawnContext,
    /// Whether the subagent exits after one task or stays alive for follow-up messages.
    pub lifecycle: SpawnLifecycle,
    /// Whether and how the subagent's conversation is saved to a session store.
    pub persistence: SpawnPersistence,
    /// Working directory for tool execution.
    pub cwd: PathBuf,
    /// Optional named profile override resolved from `[profiles]`.
    pub profile: Option<String>,
    /// Optional model override. Falls back to the spawner's default model.
    pub model: Option<String>,
    /// Optional reasoning effort override.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional system instruction override.
    pub system_prompt: Option<String>,
    /// Skill names pinned at session start from the spawner's [`SkillRegistry`].
    pub pinned_skills: Vec<String>,
    /// Optional allowlist of tool names exposed to the spawned agent.
    pub allowed_tools: Option<Vec<String>>,
    /// Keeps only tools declaring [`ToolSpec::read_only`] as `true` before `allowed_tools` is
    /// applied when `true`.
    pub read_only: bool,
    /// Whether lifecycle and subagent hooks fire for this run. Defaults to `true`.
    pub fire_hooks: bool,
    /// Optional turn cap override. Falls back to the spawner's default turn cap.
    pub max_turns: Option<usize>,
    /// Optional `Stop` hook block cap override. Falls back to the spawner's default.
    pub max_stop_blocks: Option<usize>,
    /// Optional nesting depth cap override. Falls back to the spawner's default depth cap.
    pub max_depth: Option<usize>,
    /// Optional workspace trust state propagated to the spawned agent's [`ToolContext`].
    pub trusted: Option<bool>,
    /// Optional session identifier propagated to the spawned agent's [`ToolContext`] when the run
    /// does not create or attach a persisted session.
    pub session_id: Option<String>,
    /// Optional calling agent identifier assigned to the spawned agent's [`ToolContext`]. Defaults
    /// to a generated `"subagent-<N>"` identifier.
    pub agent_id: Option<String>,
}

impl SpawnSpec {
    /// Creates a [`SpawnSpec`] with [`SpawnContext::Fresh`], [`SpawnLifecycle::OneShot`], and
    /// [`SpawnPersistence::Ephemeral`].
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            prompt: prompt.into(),
            context: SpawnContext::Fresh,
            lifecycle: SpawnLifecycle::OneShot,
            persistence: SpawnPersistence::Ephemeral,
            cwd: cwd.into(),
            profile: None,
            model: None,
            reasoning_effort: None,
            system_prompt: None,
            pinned_skills: Vec::new(),
            allowed_tools: None,
            read_only: false,
            fire_hooks: true,
            max_turns: None,
            max_stop_blocks: None,
            max_depth: None,
            trusted: None,
            session_id: None,
            agent_id: None,
        }
    }

    /// Creates a single-turn, read-only, tool-free, hook-free ephemeral fork over `history`.
    pub fn ephemeral_fork(
        prompt: impl Into<String>,
        cwd: impl Into<PathBuf>,
        history: Vec<Message>,
    ) -> Self {
        Self {
            context: SpawnContext::Fork(history),
            lifecycle: SpawnLifecycle::OneShot,
            persistence: SpawnPersistence::Ephemeral,
            allowed_tools: Some(Vec::new()),
            read_only: true,
            fire_hooks: false,
            max_turns: Some(1),
            max_stop_blocks: Some(0),
            ..Self::new(prompt, cwd)
        }
    }
}

/// Errors produced when spawning or running a subagent.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SpawnError {
    /// Spawning would exceed the configured nesting depth limit.
    #[error("subagent depth limit reached ({depth} >= {max_depth})")]
    MaxDepthExceeded {
        /// Current nesting depth of the caller.
        depth: usize,
        /// Configured maximum nesting depth.
        max_depth: usize,
    },

    /// Requested profile name was not found in configuration.
    #[error("unknown profile `{0}`")]
    UnknownProfile(String),

    /// Configured model entry referenced a provider missing from `[providers]`.
    #[error("model `{model}` references unknown provider `{provider}`")]
    UnknownProvider {
        /// Model key in `[models]`.
        model: String,
        /// Missing provider key.
        provider: String,
    },

    /// Building a provider wire client failed.
    #[error("failed to initialize provider wire: {0}")]
    WireError(String),

    /// Creating, attaching, or updating a persisted session failed.
    #[error("subagent session error: {0}")]
    SessionError(String),

    /// The spawned agent reported a runtime or wire error.
    #[error("subagent error: {0}")]
    AgentError(String),

    /// The agent event stream ended before emitting a terminal event.
    #[error("subagent stream ended unexpectedly without completion")]
    UnexpectedEnd,

    /// Teammate name was empty, whitespace-only, or reserved.
    #[error("invalid teammate name `{0}`")]
    InvalidTeammateName(String),

    /// A teammate with the given name is already registered in the team.
    #[error("duplicate teammate name `{0}`")]
    DuplicateTeammate(String),
}

/// Outcome of a completed subagent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnResult {
    /// Final assistant text produced by the spawned agent.
    pub text: String,
    /// Total token usage summed across all turns of the run.
    pub usage: Usage,
    /// Total number of model turns executed.
    pub turns: usize,
    /// Reason the spawned agent loop terminated.
    pub stop_reason: AgentStopReason,
    /// Full conversation history from the run.
    pub messages: Vec<Message>,
    /// Persisted session identifier when the run was backed by a [`SessionStore`].
    pub session_id: Option<String>,
}

/// Active streaming subagent run returned by [`AgentSpawner::spawn_stream`].
pub struct SpawnRun {
    /// Incremental event stream emitted by the spawned [`Agent`].
    pub stream: AgentEventStream,
    /// Persisted session identifier when the run is backed by a [`SessionStore`].
    pub session_id: Option<String>,
    /// Resolved human-friendly model display name (falling back to wire model identifier).
    pub model: String,
}

/// Persisted session fork returned by [`AgentSpawner::fork_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkedSession {
    /// Metadata record for the newly created child session.
    pub record: SessionRecord,
    /// Hydrated active conversation history of the forked session.
    pub messages: Vec<Message>,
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
            model: _,
        } = self.spawn_stream(spec, options)?;

        let mut usage = Usage::default();
        let mut fallback_text = String::new();
        let mut compacted = false;
        let mut outcome = Err(SpawnError::UnexpectedEnd);

        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::TextDelta(delta) => fallback_text.push_str(&delta),

                AgentEvent::TurnUsage(turn_usage) => usage += turn_usage,

                AgentEvent::Compacted { .. } => compacted = true,

                AgentEvent::Done {
                    reason,
                    turns,
                    messages,
                } => {
                    let (to_persist, persisted_prefix_len) = if is_new_session && !compacted {
                        let skip = prefix_len.min(messages.len());
                        (&messages[skip..], 0)
                    } else {
                        (messages.as_slice(), prefix_len)
                    };
                    if let Err(err) = self.persist_spawn_messages_with_compaction(
                        session_id.as_deref(),
                        to_persist,
                        persisted_prefix_len,
                        compacted,
                    ) {
                        outcome = Err(err);
                        break;
                    }

                    let text = extract_final_assistant_text(&messages).unwrap_or(fallback_text);
                    let returned_messages = match lifecycle {
                        SpawnLifecycle::OneShot => Vec::new(),
                        SpawnLifecycle::Persistent => messages,
                    };
                    outcome = Ok(SpawnResult {
                        text,
                        usage,
                        turns,
                        stop_reason: reason,
                        messages: returned_messages,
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
                .map(|result| result.text.clone())
                .filter(|text| !text.is_empty());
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
            .map_or_else(SessionMode::default, |handle| {
                *crate::read_unpoisoned(handle)
            });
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
        let store = crate::lock_unpoisoned(store);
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
        let store = crate::lock_unpoisoned(store);
        store
            .append_turn_messages(session_id, messages, prefix_len, compacted)
            .map_err(|err| SpawnError::SessionError(err.to_string()))
    }

    pub(super) async fn run_subagent_stop_hook(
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
                let store = crate::lock_unpoisoned(store);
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
                let store = crate::lock_unpoisoned(store);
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

/// Built-in tool that delegates a self-contained task to a spawned [`Agent`].
pub struct InvokeSubagentTool {
    spawner: AgentSpawner,
    team: Option<Arc<TeamHandle>>,
}

impl InvokeSubagentTool {
    /// Creates an [`InvokeSubagentTool`] backed by `spawner` for foreground subagents only.
    pub fn new(spawner: AgentSpawner) -> Self {
        Self {
            spawner,
            team: None,
        }
    }

    /// Creates an [`InvokeSubagentTool`] backed by `spawner` and a shared [`TeamHandle`] for
    /// background subagents and persistent teammates.
    pub fn with_team(mut spawner: AgentSpawner, team: Arc<TeamHandle>) -> Self {
        spawner.team = Some(Arc::downgrade(&team));
        Self {
            spawner,
            team: Some(team),
        }
    }

    fn execute_background(
        &self,
        ctx: &ToolContext,
        mut spec: SpawnSpec,
        persistent: bool,
        name: Option<String>,
        description: Option<&str>,
        notify_on_complete: Option<bool>,
    ) -> ToolOutput {
        let Some(team) = &self.team else {
            return ToolOutput::error(
                "background subagents are not supported in this runtime".to_owned(),
            );
        };

        let description = description
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map(str::to_owned);

        spec.lifecycle = if persistent {
            SpawnLifecycle::Persistent
        } else {
            SpawnLifecycle::OneShot
        };
        if self.spawner.session_store.is_some() {
            spec.persistence = SpawnPersistence::PersistNew {
                parent_session_id: ctx.session_id.clone(),
                title: description.clone(),
            };
        }

        let notify_peer = if persistent || notify_on_complete == Some(false) {
            None
        } else {
            Some(derive_notify_peer(ctx.agent_id.as_deref()))
        };

        let options = TeamSpawnOptions {
            name,
            description,
            notify_peer,
            spawner_override: Some(self.spawner.clone()),
        };
        match team.spawn_agent(options, spec) {
            Ok(name) => {
                let kind = if persistent {
                    "persistent teammate"
                } else {
                    "background subagent"
                };
                ToolOutput::ok(format!(
                    "Spawned {kind} `{name}`. It is running in the background."
                ))
            }
            Err(err) => ToolOutput::error(err.to_string()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeSubagentArgs {
    prompt: String,
    description: Option<String>,
    profile: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    system_prompt: Option<String>,
    allowed_tools: Option<Vec<String>>,
    max_turns: Option<usize>,
    background: Option<bool>,
    persistent: Option<bool>,
    name: Option<String>,
    notify_on_complete: Option<bool>,
}

#[async_trait]
impl Tool for InvokeSubagentTool {
    fn spec(&self) -> ToolSpec {
        let mut description =
            "Delegate a self-contained task to a fresh subagent and return its final response."
                .to_owned();
        let described: Vec<(&str, &str)> = self
            .spawner
            .profiles
            .iter()
            .filter_map(|(name, profile)| {
                profile
                    .description
                    .as_deref()
                    .map(|desc| (name.as_str(), desc))
            })
            .collect();
        if !described.is_empty() {
            description.push_str("\n\nAvailable profiles:");
            for (name, desc) in described {
                description.push_str("\n- ");
                description.push_str(name);
                description.push_str(": ");
                description.push_str(desc);
            }
        }

        ToolSpec {
            name: INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Self-contained task instructions for the subagent."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional short human-readable task description for status surfaces."
                    },
                    "profile": {
                        "type": "string",
                        "description": "Optional named agent profile providing default model, prompt, skills, and tool constraints."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model key or wire model identifier override for the subagent."
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "xhigh", "max"],
                        "description": "Optional reasoning effort level override for the subagent."
                    },
                    "system_prompt": {
                        "type": "string",
                        "description": "Optional system prompt override for the subagent."
                    },
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional allowlist of tool names available to the subagent."
                    },
                    "max_turns": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of model turns for the subagent."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "When true, run asynchronously in the background and return immediately with the assigned agent name."
                    },
                    "persistent": {
                        "type": "boolean",
                        "description": "When true, keep the background agent alive as a teammate that receives follow-up mailbox messages (implies background: true)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional unique name for a background agent (auto-generated when omitted)."
                    },
                    "notify_on_complete": {
                        "type": "boolean",
                        "description": "Whether to send a mailbox notification to the caller when a one-shot background subagent completes (default true)."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            display_arg: Some("prompt".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: InvokeSubagentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if parsed.prompt.trim().is_empty() {
            return Err(ToolError::InvalidArgs(
                "prompt must not be empty".to_owned(),
            ));
        }

        if let Some(0) = parsed.max_turns {
            return Err(ToolError::InvalidArgs(
                "max_turns must be at least 1".to_owned(),
            ));
        }

        let persistent = parsed.persistent.unwrap_or(false);
        if persistent && parsed.background == Some(false) {
            return Err(ToolError::InvalidArgs(
                "persistent subagents require background execution (cannot set background: false)"
                    .to_owned(),
            ));
        }
        let background = parsed.background.unwrap_or(persistent);

        if !background && parsed.name.is_some() {
            return Err(ToolError::InvalidArgs(
                "name is only supported for background subagents".to_owned(),
            ));
        }

        let (profile_name, profile) = match parsed.profile.as_deref() {
            Some(raw_profile) => {
                let name = raw_profile.trim();
                if name.is_empty() {
                    return Err(ToolError::InvalidArgs(
                        "profile must not be empty".to_owned(),
                    ));
                }
                match self.spawner.profiles.get(name) {
                    Some(found) => (Some(name.to_owned()), Some(found)),
                    None => {
                        return Ok(ToolOutput::error(format_unknown_profile_error(
                            name,
                            &self.spawner.profiles,
                        )));
                    }
                }
            }
            None => (None, None),
        };

        let mut spec = SpawnSpec::new(parsed.prompt, ctx.cwd.clone());
        spec.trusted = ctx.trusted;
        spec.session_id.clone_from(&ctx.session_id);
        spec.profile = profile_name;
        spec.model = parsed.model;
        spec.reasoning_effort = parsed
            .reasoning_effort
            .or_else(|| profile.and_then(|p| p.reasoning_effort));
        spec.system_prompt = parsed
            .system_prompt
            .or_else(|| profile.and_then(|p| p.system_prompt.clone()));
        spec.pinned_skills = profile.map(|p| p.skills.clone()).unwrap_or_default();
        spec.allowed_tools = intersect_allowed_tools(
            profile.and_then(|p| p.tools.as_deref()),
            parsed.allowed_tools,
        );
        spec.read_only = profile.is_some_and(|p| p.read_only);
        spec.max_turns = parsed
            .max_turns
            .or_else(|| profile.and_then(|p| p.max_turns));

        if background {
            return Ok(self.execute_background(
                ctx,
                spec,
                persistent,
                parsed.name,
                parsed.description.as_deref(),
                parsed.notify_on_complete,
            ));
        }

        let options = RunOptions::default().with_cancel(ctx.cancel.clone());
        match self.spawner.spawn_with_options(spec, options).await {
            Ok(result) => Ok(ToolOutput::ok(result.text)),
            Err(err) => Ok(ToolOutput::error(err.to_string())),
        }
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

fn derive_notify_peer(agent_id: Option<&str>) -> String {
    let Some(raw) = agent_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return ROOT_PEER_ID.to_owned();
    };
    if raw == ROOT_AGENT_ID {
        return ROOT_PEER_ID.to_owned();
    }
    raw.strip_prefix("teammate:")
        .or_else(|| raw.strip_prefix("subagent:"))
        .filter(|stripped| !stripped.is_empty())
        .map_or_else(|| ROOT_PEER_ID.to_owned(), str::to_owned)
}

fn format_unknown_profile_error(name: &str, profiles: &BTreeMap<String, AgentProfile>) -> String {
    if profiles.is_empty() {
        format!("unknown profile `{name}` (no profiles configured)")
    } else {
        let available: Vec<&str> = profiles.keys().map(String::as_str).collect();
        let available = available.join(", ");
        format!("unknown profile `{name}` (available profiles: {available})")
    }
}

fn intersect_allowed_tools(
    profile_tools: Option<&[String]>,
    call_tools: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (profile_tools, call_tools) {
        (Some(profile_list), Some(call_list)) => {
            let allowed: HashSet<&str> = profile_list.iter().map(String::as_str).collect();
            Some(
                call_list
                    .into_iter()
                    .filter(|tool| allowed.contains(tool.as_str()))
                    .collect(),
            )
        }
        (Some(profile_list), None) => Some(profile_list.to_vec()),
        (None, call_list) => call_list,
    }
}

#[cfg(test)]
mod tests;
