//! Built-in `invoke_subagent` tool implementation and argument schema.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use indoc::indoc;
use ox_protocol::display::ToolDisplay;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    AgentSpawner, DefaultModelSummary, PromoteOutcome, SpawnLifecycle, SpawnPersistence, SpawnSpec,
    TeamHandle, TeamSpawnOptions,
};
#[cfg(doc)]
use crate::agent::Agent;
use crate::agent::{ROOT_AGENT_ID, RunOptions};
use crate::client::ReasoningEffort;
use crate::config::AgentProfile;
use crate::mailbox::ROOT_PEER_ID;
use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Tool name registered by [`InvokeSubagentTool`].
pub const INVOKE_SUBAGENT_TOOL_NAME: &str = "invoke_subagent";

const MAX_SPEC_MODEL_KEYS: usize = 20;
const MAX_PROFILE_TOOLS: usize = 12;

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

    async fn execute_foreground_team(
        &self,
        team: &Arc<TeamHandle>,
        ctx: &ToolContext,
        spec: SpawnSpec,
        description: Option<&str>,
        notify_on_complete: Option<bool>,
    ) -> ToolOutput {
        let description = description
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map(str::to_owned);
        let notify_peer = if notify_on_complete == Some(false) {
            None
        } else {
            Some(derive_notify_peer(ctx.agent_id.as_deref()))
        };
        let options = TeamSpawnOptions {
            name: None,
            description: description.clone(),
            notify_peer: None,
            spawner_override: Some(self.spawner.clone()),
        };
        let mut handle = match team.spawn_foreground(options, spec, ctx.progress.clone()) {
            Ok(handle) => handle,
            Err(err) => return ToolOutput::error(err.to_string()),
        };

        let result = tokio::select! {
            biased;
            res = handle.wait() => res,
            () = ctx.cancel.cancelled() => {
                handle.cancel();
                return ToolOutput::error(crate::CANCELLED_BY_USER_MESSAGE);
            }
            () = ctx.detach.cancelled() => {
                let will_notify = notify_peer.is_some();
                match handle.promote_to_background(notify_peer) {
                    PromoteOutcome::Promoted { name, .. } => {
                        let mut display = ToolDisplay::default()
                            .with_preview(format!("moved to background ({name})"));
                        if let Some(summary) = description
                            .as_deref()
                            .and_then(ox_protocol::display::sanitize_single_line)
                        {
                            display = display.with_summary(summary);
                        }
                        let message = if will_notify {
                            format!(
                                "Moved subagent `{name}` to background. It will notify you when complete."
                            )
                        } else {
                            format!("Moved subagent `{name}` to background.")
                        };
                        let mut output = ToolOutput::ok(message);
                        if let Ok(value) = serde_json::to_value(display) {
                            output = output.with_display(value);
                        }
                        return output;
                    }
                    PromoteOutcome::AlreadyFinished => handle.wait().await,
                }
            }
        };
        match result {
            Ok(result) => ToolOutput::ok(result.text),
            Err(err) => ToolOutput::error(err.to_string()),
        }
    }

    fn build_description(&self) -> String {
        let mut description =
            "Delegate a self-contained task to a fresh subagent and return its final response."
                .to_owned();

        let default_target = format_default_model_target(&self.spawner.default_model_summary());
        _ = write!(
            description,
            "\n\nDefault model routing: omitting `model` (and any profile without a `model`) inherits the active session model ({default_target})."
        );

        if self.team.is_some() {
            description.push_str("\n\n");
            description.push_str(indoc! {"
                Background execution:
                - Runs in the foreground by default and returns the final response directly.
                - Pass `background: true` for long-running or parallel work to return immediately with the assigned agent name and receive a completion notification by default (`notify_on_complete: true`).
                - Pass `persistent: true` (implies `background: true`) to keep a teammate alive for follow-up `send_message` turns."
            });
        } else {
            description.push_str(
                "\n\nBackground execution: foreground only in this runtime (`background: true` and `persistent: true` are unavailable).",
            );
        }

        let model_keys = self.spawner.configured_model_keys();
        let model_provider_map: BTreeMap<&str, &str> = model_keys
            .iter()
            .map(|(key, provider)| (key.as_str(), provider.as_str()))
            .collect();

        let described: Vec<(&str, &str, &AgentProfile)> = self
            .spawner
            .profiles
            .iter()
            .filter_map(|(name, profile)| {
                profile
                    .description
                    .as_deref()
                    .map(|desc| (name.as_str(), desc, profile))
            })
            .collect();
        if !described.is_empty() {
            description.push_str("\n\nAvailable profiles:");
            for (name, desc, profile) in described {
                let meta = format_profile_metadata(profile, &model_provider_map);
                if meta.is_empty() {
                    _ = write!(description, "\n- {name}: {desc}");
                } else {
                    _ = write!(description, "\n- {name}: {desc} [{meta}]");
                }
            }
        }

        if !model_keys.is_empty() {
            description.push_str("\n\nAvailable model keys:");
            for (key, provider) in model_keys.iter().take(MAX_SPEC_MODEL_KEYS) {
                _ = write!(description, "\n- {key} (provider: {provider})");
            }
            if model_keys.len() > MAX_SPEC_MODEL_KEYS {
                let remaining = model_keys.len() - MAX_SPEC_MODEL_KEYS;
                _ = write!(description, "\n- ... ({remaining} more)");
            }
        }
        description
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
        let description = self.build_description();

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
                        "description": "Optional model override preserving the profile's other defaults and constraints. Pass a configured `[models.<key>]` alias to select both that model and its configured provider, or a raw wire model identifier to stay on the current session's provider and wire."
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
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("prompt".to_owned()),
        }
    }

    fn supports_background(&self) -> bool {
        self.team.is_some()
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

        if let Some(team) = &self.team {
            return Ok(self
                .execute_foreground_team(
                    team,
                    ctx,
                    spec,
                    parsed.description.as_deref(),
                    parsed.notify_on_complete,
                )
                .await);
        }

        let options = RunOptions::default().with_cancel(ctx.cancel.clone());
        match self
            .spawner
            .spawn_with_progress(spec, options, ctx.progress.clone())
            .await
        {
            Ok(result) => Ok(ToolOutput::ok(result.text)),
            Err(err) => Ok(ToolOutput::error(err.to_string())),
        }
    }
}

fn format_default_model_target(summary: &DefaultModelSummary) -> String {
    let model = &summary.model;
    let distinct_key = summary.model_key.as_deref().filter(|key| *key != model);
    match (distinct_key, summary.provider.as_deref()) {
        (Some(key), Some(provider)) => format!("`{key}` (`{model}`, provider: {provider})"),
        (Some(key), None) => format!("`{key}` (`{model}`)"),
        (None, Some(provider)) => format!("`{model}` (provider: {provider})"),
        (None, None) => format!("`{model}`"),
    }
}

fn format_profile_metadata(
    profile: &AgentProfile,
    model_providers: &BTreeMap<&str, &str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    match (profile.read_only, profile.tools.as_deref()) {
        (true, Some(tools)) => {
            let formatted = format_profile_tools(tools);
            parts.push(format!("read-only, {formatted}"));
        }
        (true, None) => {
            parts.push("read-only, mutating tools excluded".to_owned());
        }
        (false, Some(tools)) => {
            parts.push(format_profile_tools(tools));
        }
        (false, None) => {}
    }

    if let Some(model) = profile.model.as_deref() {
        if let Some(provider) = model_providers.get(model) {
            parts.push(format!("model: {model} (provider: {provider})"));
        } else {
            parts.push(format!("model: {model}"));
        }
    }

    if let Some(effort) = profile.reasoning_effort {
        parts.push(format!("effort: {effort}"));
    }

    if let Some(max_turns) = profile.max_turns {
        parts.push(format!("max_turns: {max_turns}"));
    }

    parts.join("; ")
}

fn format_profile_tools(tools: &[String]) -> String {
    if tools.is_empty() {
        return "tools: none".to_owned();
    }
    let mut listed: Vec<_> = tools.iter().take(MAX_PROFILE_TOOLS).cloned().collect();
    if tools.len() > MAX_PROFILE_TOOLS {
        let remaining = tools.len() - MAX_PROFILE_TOOLS;
        listed.push(format!("... ({remaining} more)"));
    }
    let joined = listed.join(", ");
    format!("tools: {joined}")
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
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{DefaultModelSummary, InvokeSubagentTool, format_default_model_target};
    use crate::catalog::ModelCatalog;
    use crate::client::{ReasoningEffort, Wire};
    use crate::config::{AgentProfile, ModelConfig, ProviderWire};
    use crate::subagent::{
        AgentSpawner, ConfigModelResolver, ModelResolution, ResolvedModelTarget, TeamHandle,
    };
    use crate::test_support::{ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, test_provider_config};
    use crate::tools::{Tool as _, ToolRegistry};

    #[test]
    fn invoke_subagent_spec_documents_default_model_routing_and_dynamic_switch() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

        let fallback_spawner =
            AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL);
        let fallback_desc = InvokeSubagentTool::new(fallback_spawner).spec().description;
        assert!(
            fallback_desc.contains(&format!(
                "Default model routing: omitting `model` (and any profile without a `model`) inherits the active session model (`{TEST_MODEL}`)."
            )),
            "unexpected fallback description: {fallback_desc}"
        );

        let default_target = test_default_target(&wire);
        let models = BTreeMap::from([
            ("main".to_owned(), test_model_config("primary", TEST_MODEL)),
            (
                "alt".to_owned(),
                test_model_config("secondary", TEST_MODEL_ALT),
            ),
        ]);
        let resolver = Arc::new(
            ConfigModelResolver::new(
                Arc::clone(&wire),
                Some("primary".to_owned()),
                default_target,
                BTreeMap::new(),
                models,
                BTreeMap::new(),
                ModelCatalog::default(),
            )
            .with_default_model_key(Some("main".to_owned())),
        );
        let spawner =
            AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL)
                .with_model_resolver(resolver.clone());
        let tool = InvokeSubagentTool::new(spawner);

        let initial_desc = tool.spec().description;
        assert!(
            initial_desc.contains(&format!(
                "Default model routing: omitting `model` (and any profile without a `model`) inherits the active session model (`main` (`{TEST_MODEL}`, provider: primary))."
            )),
            "unexpected initial description: {initial_desc}"
        );

        let switched_target = ResolvedModelTarget {
            wire,
            model: TEST_MODEL_ALT.to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
            resolution: ModelResolution::ConfiguredKey {
                key: "alt".to_owned(),
                provider_alias: "secondary".to_owned(),
            },
        };
        resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

        let switched_desc = tool.spec().description;
        assert!(
            switched_desc.contains(&format!(
                "Default model routing: omitting `model` (and any profile without a `model`) inherits the active session model (`alt` (`{TEST_MODEL_ALT}`, provider: secondary))."
            )),
            "unexpected switched description: {switched_desc}"
        );
    }

    #[test]
    fn invoke_subagent_spec_documents_background_guidance_by_team_support() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);

        let fg_desc = InvokeSubagentTool::new(spawner.clone()).spec().description;
        assert!(
            fg_desc.contains("Background execution: foreground only in this runtime"),
            "unexpected foreground-only guidance:\n{fg_desc}"
        );
        assert!(!fg_desc.contains("Pass `background: true` for long-running"));

        let team = Arc::new(TeamHandle::new(spawner.clone()));
        let team_desc = InvokeSubagentTool::with_team(spawner, team)
            .spec()
            .description;
        assert!(team_desc.contains("Background execution:\n"));
        assert!(team_desc.contains("`background: true`"));
        assert!(team_desc.contains("`notify_on_complete: true`"));
        assert!(team_desc.contains("`persistent: true`"));
        assert!(team_desc.contains("`send_message`"));
    }

    #[test]
    fn invoke_subagent_spec_annotates_profile_metadata_and_hides_without_description() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let default_target = test_default_target(&wire);
        let models = BTreeMap::from([(
            "fast".to_owned(),
            test_model_config("secondary", TEST_MODEL_ALT),
        )]);
        let many_tools: Vec<String> = (0..15).map(|idx| format!("tool_{idx:02}")).collect();
        let profiles = BTreeMap::from([
            (
                "explorer".to_owned(),
                AgentProfile {
                    description: Some("Read-only researcher".to_owned()),
                    model: Some("fast".to_owned()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                    read_only: true,
                    max_turns: Some(8),
                    ..AgentProfile::default()
                },
            ),
            (
                "inspector".to_owned(),
                AgentProfile {
                    description: Some("Inspector".to_owned()),
                    read_only: true,
                    tools: Some(vec!["read".to_owned()]),
                    ..AgentProfile::default()
                },
            ),
            (
                "many".to_owned(),
                AgentProfile {
                    description: Some("Broad worker".to_owned()),
                    tools: Some(many_tools),
                    model: Some("raw-wire".to_owned()),
                    ..AgentProfile::default()
                },
            ),
            (
                "no-tools".to_owned(),
                AgentProfile {
                    description: Some("Pure thinker".to_owned()),
                    tools: Some(Vec::new()),
                    ..AgentProfile::default()
                },
            ),
            (
                "plain".to_owned(),
                AgentProfile {
                    description: Some("Plain helper".to_owned()),
                    ..AgentProfile::default()
                },
            ),
            (
                "hidden".to_owned(),
                AgentProfile {
                    model: Some("fast".to_owned()),
                    read_only: true,
                    ..AgentProfile::default()
                },
            ),
        ]);
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("primary".to_owned()),
            default_target,
            BTreeMap::new(),
            models,
            profiles.clone(),
            ModelCatalog::default(),
        ));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
            .with_model_resolver(resolver)
            .with_profiles(Arc::new(profiles));
        let desc = InvokeSubagentTool::new(spawner).spec().description;

        assert!(
            desc.contains(
                "- explorer: Read-only researcher [read-only, mutating tools excluded; model: fast (provider: secondary); effort: low; max_turns: 8]"
            ),
            "unexpected explorer line in:\n{desc}"
        );
        assert!(desc.contains("- inspector: Inspector [read-only, tools: read]"));
        assert!(
            desc.contains(
                "- many: Broad worker [tools: tool_00, tool_01, tool_02, tool_03, tool_04, tool_05, tool_06, tool_07, tool_08, tool_09, tool_10, tool_11, ... (3 more); model: raw-wire]"
            ),
            "unexpected many line in:\n{desc}"
        );
        assert!(
            desc.contains("- no-tools: Pure thinker [tools: none]"),
            "unexpected no-tools line in:\n{desc}"
        );
        assert!(
            desc.contains("\n- plain: Plain helper\n") || desc.ends_with("\n- plain: Plain helper"),
            "plain profile should not carry empty metadata brackets:\n{desc}"
        );
        assert!(
            !desc.contains("hidden"),
            "profiles without a description must stay hidden:\n{desc}"
        );
    }

    #[test]
    fn invoke_subagent_spec_clarifies_model_and_lists_available_model_keys() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let default_target = test_default_target(&wire);
        let providers = BTreeMap::from([(
            "primary".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let mut models = BTreeMap::new();
        for idx in 0..22 {
            models.insert(
                format!("model-{idx:02}"),
                test_model_config("primary", &format!("wire-model-{idx:02}")),
            );
        }
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("primary".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            ModelCatalog::default(),
        ));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
            .with_model_resolver(resolver);
        let spec = InvokeSubagentTool::new(spawner).spec();

        let model_desc = spec.input_schema["properties"]["model"]["description"]
            .as_str()
            .expect("model property description");
        assert!(model_desc.contains("[models.<key>]"));
        assert!(model_desc.contains("raw wire model identifier"));
        assert!(model_desc.contains("current session's provider"));

        assert!(spec.description.contains("Available model keys:"));
        assert!(spec.description.contains("- model-00 (provider: primary)"));
        assert!(spec.description.contains("- model-19 (provider: primary)"));
        assert!(!spec.description.contains("- model-20 (provider: primary)"));
        assert!(spec.description.contains("- ... (2 more)"));
    }

    #[test]
    fn default_model_target_omits_absent_and_duplicate_fields() {
        for (key, provider, expected) in [
            (None, None, "`test-model`"),
            (Some(TEST_MODEL), None, "`test-model`"),
            (Some("main"), None, "`main` (`test-model`)"),
            (None, Some("primary"), "`test-model` (provider: primary)"),
            (
                Some(TEST_MODEL),
                Some("primary"),
                "`test-model` (provider: primary)",
            ),
            (
                Some("main"),
                Some("primary"),
                "`main` (`test-model`, provider: primary)",
            ),
        ] {
            let summary = DefaultModelSummary {
                model_key: key.map(str::to_owned),
                model: TEST_MODEL.to_owned(),
                provider: provider.map(str::to_owned),
            };
            assert_eq!(format_default_model_target(&summary), expected);
        }
    }

    fn test_model_config(provider: &str, model: &str) -> ModelConfig {
        ModelConfig {
            provider: provider.to_owned(),
            model: model.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        }
    }

    fn test_default_target(wire: &Arc<dyn Wire>) -> ResolvedModelTarget {
        ResolvedModelTarget {
            wire: Arc::clone(wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        }
    }
}
