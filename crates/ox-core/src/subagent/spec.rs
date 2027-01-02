//! Subagent spawn specifications, lifecycle policies, errors, and outcome types.

use std::path::PathBuf;

use thiserror::Error;

#[cfg(doc)]
use super::AgentSpawner;
use super::ModelResolution;
#[cfg(doc)]
use crate::agent::Agent;
use crate::agent::{AgentEventStream, AgentStopReason};
use crate::catalog::ModelPricing;
use crate::client::{ReasoningEffort, Usage};
use crate::config::ModelRoleError;
use crate::message::Message;
#[cfg(doc)]
use crate::message::ToolSpec;
use crate::session::SessionRecord;
#[cfg(doc)]
use crate::session::SessionStore;
#[cfg(doc)]
use crate::tools::ToolContext;

/// Default maximum nesting depth for subagent delegation.
pub const DEFAULT_MAX_DEPTH: usize = 3;

/// Initial conversation context for a spawned [`Agent`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum SpawnContext {
    /// Start with a clean conversation containing only the spawn prompt.
    #[default]
    Fresh,
    /// Fork from a parent conversation's message history with the spawn prompt appended.
    Fork(Vec<Message>),
}

impl SpawnContext {
    pub(super) fn history_len(&self) -> usize {
        match self {
            Self::Fresh => 0,
            Self::Fork(history) => history.len(),
        }
    }

    pub(super) fn into_history(self) -> Vec<Message> {
        match self {
            Self::Fresh => Vec::new(),
            Self::Fork(history) => history,
        }
    }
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
    /// Initial conversation history and how to apply the spawn prompt.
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
    /// Pinned context identifiers preloaded at session start (for example profile skill names).
    pub pinned_context: Vec<String>,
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
            pinned_context: Vec::new(),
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

    /// A `@<role>` logical model role alias could not be resolved.
    #[error(transparent)]
    ModelRole(#[from] ModelRoleError),

    /// Configured model entry referenced a provider missing from `[providers]`.
    #[error("{}", format_unknown_provider(model, provider, available_providers))]
    UnknownProvider {
        /// Model key in `[models]`.
        model: String,
        /// Missing provider key.
        provider: String,
        /// Sorted configured provider keys available in `[providers]`.
        available_providers: Vec<String>,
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
    /// Resolved display name of the model that ran this subagent.
    pub model: String,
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
    /// Resolved token pricing for the spawned model, when available.
    pub pricing: Option<ModelPricing>,
    /// Optional resolved provider wire name reported by the target.
    pub provider: Option<String>,
    /// How the target model was resolved for this run.
    pub resolution: ModelResolution,
}

/// Persisted session fork returned by [`AgentSpawner::fork_session_async`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkedSession {
    /// Metadata record for the newly created child session.
    pub record: SessionRecord,
    /// Hydrated active conversation history of the forked session.
    pub messages: Vec<Message>,
}

fn format_unknown_provider(model: &str, provider: &str, available_providers: &[String]) -> String {
    if available_providers.is_empty() {
        format!("model `{model}` references unknown provider `{provider}`")
    } else {
        let available = available_providers.join(", ");
        format!(
            "model `{model}` references unknown provider `{provider}` (configured providers: {available})"
        )
    }
}
