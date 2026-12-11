//! Unified subagent spawning (`Agent` + [`SpawnSpec`]) and the `invoke_subagent` tool.

mod resolver;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

pub use self::resolver::{ConfigModelResolver, ModelResolver, ResolvedModelTarget};
use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_STOP_BLOCKS, DEFAULT_MAX_TURNS,
    RunOptions,
};
use crate::client::{ReasoningEffort, Usage, Wire};
use crate::config::AgentProfile;
use crate::hooks::{HookInput, HookRunner};
use crate::message::{ContentBlock, Message, Role, ToolSpec};
use crate::skills::SkillRegistry;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

/// Default maximum nesting depth for subagent delegation.
pub const DEFAULT_MAX_DEPTH: usize = 3;

/// Tool name registered by [`InvokeSubagentTool`].
pub const INVOKE_SUBAGENT_TOOL_NAME: &str = "invoke_subagent";

/// Mutating tool names stripped when `read_only` is enabled.
pub const MUTATING_TOOLS: &[&str] = &["write", "edit", "bash"];

/// Returns a cloned [`ToolRegistry`] containing only the tools permitted by `allowed_tools` and
/// `read_only`.
///
/// When `read_only` is `true`, [`MUTATING_TOOLS`] are stripped before `allowed_tools` is applied.
#[must_use]
pub fn filter_tool_registry(
    tools: &ToolRegistry,
    allowed_tools: Option<&[String]>,
    read_only: bool,
) -> ToolRegistry {
    let allowed_set: Option<HashSet<&str>> =
        allowed_tools.map(|list| list.iter().map(String::as_str).collect());
    let mut filtered = ToolRegistry::new();

    for tool_spec in tools.specs() {
        if read_only && MUTATING_TOOLS.contains(&tool_spec.name.as_str()) {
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SpawnContext {
    /// Start with a clean conversation containing only the spawn prompt.
    #[default]
    Fresh,
    /// Continue from an existing message history with the spawn prompt appended.
    Fork(Vec<Message>),
}

/// Lifecycle policy for a spawned [`Agent`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpawnLifecycle {
    /// Run to completion and return the final output.
    #[default]
    OneShot,
    /// Run to completion and preserve the full message history for follow-up turns.
    Persistent,
}

/// Specification describing how to spawn an [`Agent`] for a delegated task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// User prompt that starts the spawned agent's run.
    pub prompt: String,
    /// Conversation history policy (`Fresh` or `Fork`).
    pub context: SpawnContext,
    /// Lifecycle policy (`OneShot` or `Persistent`).
    pub lifecycle: SpawnLifecycle,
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
    /// Optional allowlist of tool names exposed to the spawned agent.
    pub allowed_tools: Option<Vec<String>>,
    /// Optional turn cap override. Falls back to the spawner's default turn cap.
    pub max_turns: Option<usize>,
    /// Optional `Stop` hook block cap override. Falls back to the spawner's default.
    pub max_stop_blocks: Option<usize>,
    /// Optional nesting depth cap override. Falls back to the spawner's default depth cap.
    pub max_depth: Option<usize>,
    /// Strips mutating tools (`write`, `edit`, `bash`) before `allowed_tools` when `true`.
    pub read_only: bool,
    /// Skill names pinned at session start from the spawner's [`SkillRegistry`].
    pub pinned_skills: Vec<String>,
}

impl SpawnSpec {
    /// Creates a [`SpawnSpec`] with [`SpawnContext::Fresh`] and [`SpawnLifecycle::OneShot`].
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            prompt: prompt.into(),
            context: SpawnContext::Fresh,
            lifecycle: SpawnLifecycle::OneShot,
            cwd: cwd.into(),
            profile: None,
            model: None,
            reasoning_effort: None,
            system_prompt: None,
            allowed_tools: None,
            max_turns: None,
            max_stop_blocks: None,
            max_depth: None,
            read_only: false,
            pinned_skills: Vec::new(),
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
    #[error("unknown model profile `{0}`")]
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

    /// The spawned agent reported a runtime or wire error.
    #[error("subagent error: {0}")]
    AgentError(String),

    /// The agent event stream ended before emitting a terminal event.
    #[error("subagent stream ended unexpectedly without completion")]
    UnexpectedEnd,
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
}

/// Factory that spawns real [`Agent`] instances from a [`SpawnSpec`].
#[derive(Clone)]
pub struct AgentSpawner {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    default_model: String,
    default_max_turns: usize,
    default_max_stop_blocks: usize,
    default_max_depth: usize,
    current_depth: usize,
    hooks: HookRunner,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    profiles: Arc<BTreeMap<String, AgentProfile>>,
    skills: Arc<SkillRegistry>,
}

impl AgentSpawner {
    /// Creates a new [`AgentSpawner`] with [`DEFAULT_MAX_TURNS`] and [`DEFAULT_MAX_DEPTH`].
    pub fn new(
        wire: Arc<dyn Wire>,
        tools: Arc<ToolRegistry>,
        default_model: impl Into<String>,
    ) -> Self {
        Self {
            wire,
            tools,
            default_model: default_model.into(),
            default_max_turns: DEFAULT_MAX_TURNS,
            default_max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
            default_max_depth: DEFAULT_MAX_DEPTH,
            current_depth: 0,
            hooks: HookRunner::default(),
            model_resolver: None,
            profiles: Arc::new(BTreeMap::new()),
            skills: Arc::new(SkillRegistry::new()),
        }
    }

    /// Overrides the default maximum turns for spawned agents.
    #[must_use]
    pub fn with_max_turns(mut self, max_turns: usize) -> Self {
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

    /// Attaches a [`HookRunner`] passed to every spawned [`Agent`].
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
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

    /// Attaches a [`SkillRegistry`] used to resolve always-active and pinned skills for spawned
    /// agents.
    #[must_use]
    pub fn with_skills(mut self, skills: Arc<SkillRegistry>) -> Self {
        self.skills = skills;
        self
    }

    /// Spawns an [`Agent`] configured by `spec`, runs it to completion, and collects its output.
    pub async fn spawn(&self, spec: SpawnSpec) -> Result<SpawnResult, SpawnError> {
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

        let child_tools =
            self.build_child_registry(spec.allowed_tools.as_deref(), spec.read_only, max_depth);
        let subagent_cwd = spec.cwd.clone();
        let tool_ctx = ToolContext::new(spec.cwd);

        let mut config = AgentConfig::new(target.model);
        config.system = spec.system_prompt;
        config.max_output_tokens = target.max_output_tokens;
        config.reasoning_effort = target.reasoning_effort;
        config.max_turns = spec.max_turns.unwrap_or(self.default_max_turns);
        config.max_stop_blocks = spec.max_stop_blocks.unwrap_or(self.default_max_stop_blocks);
        config.context_window = target.context_window;
        config.pinned_skills = spec.pinned_skills;

        let agent = Agent::new(target.wire, child_tools, tool_ctx, config)
            .with_hooks(self.hooks.clone())
            .with_skills(Arc::clone(&self.skills));

        let mut messages = match spec.context {
            SpawnContext::Fresh => Vec::new(),
            SpawnContext::Fork(history) => history,
        };
        messages.push(Message::user(spec.prompt));

        let mut stream = agent.run(messages, RunOptions::default());
        let mut usage = Usage::default();
        let mut fallback_text = String::new();
        let mut outcome = Err(SpawnError::UnexpectedEnd);

        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::TextDelta(delta) => fallback_text.push_str(&delta),

                AgentEvent::TurnUsage(turn_usage) => usage += turn_usage,

                AgentEvent::Done {
                    reason,
                    turns,
                    messages,
                } => {
                    let text = extract_final_assistant_text(&messages).unwrap_or(fallback_text);
                    let returned_messages = match spec.lifecycle {
                        SpawnLifecycle::OneShot => Vec::new(),
                        SpawnLifecycle::Persistent => messages,
                    };
                    outcome = Ok(SpawnResult {
                        text,
                        usage,
                        turns,
                        stop_reason: reason,
                        messages: returned_messages,
                    });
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
                | AgentEvent::Compacted { .. } => {}
            }
        }

        if !self.hooks.is_empty() {
            let last_assistant_message = outcome
                .as_ref()
                .ok()
                .map(|result| result.text.clone())
                .filter(|text| !text.is_empty());
            _ = self
                .hooks
                .run(
                    &HookInput::subagent_stop(&subagent_cwd)
                        .with_last_assistant_message(last_assistant_message),
                )
                .await;
        }

        outcome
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
            max_output_tokens: None,
            reasoning_effort: resolved_effort,
            context_window: None,
        })
    }

    fn build_child_registry(
        &self,
        allowed_tools: Option<&[String]>,
        read_only: bool,
        max_depth: usize,
    ) -> Arc<ToolRegistry> {
        let mut child = filter_tool_registry(&self.tools, allowed_tools, read_only);

        if child.get(INVOKE_SUBAGENT_TOOL_NAME).is_some() {
            let mut child_spawner = self
                .clone()
                .with_depth(self.current_depth + 1)
                .with_max_depth(max_depth);
            child_spawner.tools = Arc::new(child.clone());
            child.register(Arc::new(InvokeSubagentTool::new(child_spawner)));
        }

        Arc::new(child)
    }
}

/// Built-in tool that delegates a self-contained task to a spawned [`Agent`].
pub struct InvokeSubagentTool {
    spawner: AgentSpawner,
}

impl InvokeSubagentTool {
    /// Creates an [`InvokeSubagentTool`] backed by `spawner`.
    pub fn new(spawner: AgentSpawner) -> Self {
        Self { spawner }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeSubagentArgs {
    prompt: String,
    profile: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    system_prompt: Option<String>,
    allowed_tools: Option<Vec<String>>,
    max_turns: Option<usize>,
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
                        "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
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
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            deferred: false,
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
        if let Some(model) = parsed.model {
            spec.model = Some(model);
        } else {
            spec.profile = profile_name;
        }
        spec.reasoning_effort = parsed
            .reasoning_effort
            .or_else(|| profile.and_then(|p| p.reasoning_effort));
        spec.system_prompt = parsed
            .system_prompt
            .or_else(|| profile.and_then(|p| p.system_prompt.clone()));
        spec.allowed_tools = intersect_allowed_tools(
            profile.and_then(|p| p.tools.as_deref()),
            parsed.allowed_tools,
        );
        spec.max_turns = parsed
            .max_turns
            .or_else(|| profile.and_then(|p| p.max_turns));
        spec.read_only = profile.is_some_and(|p| p.read_only);
        spec.pinned_skills = profile.map(|p| p.skills.clone()).unwrap_or_default();

        match self.spawner.spawn(spec).await {
            Ok(result) => Ok(ToolOutput::ok(result.text)),
            Err(err) => Ok(ToolOutput::error(err.to_string())),
        }
    }
}

fn format_unknown_profile_error(name: &str, profiles: &BTreeMap<String, AgentProfile>) -> String {
    if profiles.is_empty() {
        format!("unknown profile `{name}` (no profiles configured)")
    } else {
        let available: Vec<&str> = profiles.keys().map(String::as_str).collect();
        format!(
            "unknown profile `{name}` (available profiles: {})",
            available.join(", ")
        )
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

#[cfg(test)]
mod tests;
