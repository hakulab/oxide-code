//! Built-in `invoke_subagent` tool implementation and argument schema.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use indoc::indoc;
use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, sanitize_single_line,
    truncate_display_text,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    AgentSpawner, DefaultModelSummary, PromoteOutcome, SpawnError, SpawnLifecycle,
    SpawnPersistence, SpawnResult, SpawnSpec, TeamHandle, TeamSpawnOptions,
};
#[cfg(doc)]
use crate::agent::Agent;
use crate::agent::RunOptions;
use crate::client::ReasoningEffort;
use crate::config::AgentProfile;
use crate::mailbox::{ROOT_PEER_ID, peer_name_from_agent_id};
use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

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

    async fn execute_background(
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

        let summary = subagent_summary(description.as_deref(), &spec.prompt);
        let profile = spec.profile.clone();

        let options = TeamSpawnOptions {
            name,
            description,
            notify_peer,
            spawner_override: Some(self.spawner.clone()),
        };
        match team.spawn_agent(options, spec).await {
            Ok(name) => {
                let kind = if persistent {
                    "persistent teammate"
                } else {
                    "background subagent"
                };
                let model = team.snapshot(&name).map(|snapshot| snapshot.model);
                let preview = format_background_preview(
                    &name,
                    profile.as_deref(),
                    model.as_deref(),
                    persistent,
                );
                let display = build_subagent_display(summary, preview, None);
                attach_display(
                    ToolOutput::ok(format!(
                        "Spawned {kind} `{name}`. It is running in the background."
                    )),
                    display,
                )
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
        let summary = subagent_summary(description.as_deref(), &spec.prompt);
        let profile = spec.profile.clone();
        let notify_peer = if notify_on_complete == Some(false) {
            None
        } else {
            Some(derive_notify_peer(ctx.agent_id.as_deref()))
        };
        let options = TeamSpawnOptions {
            name: None,
            description,
            notify_peer: None,
            spawner_override: Some(self.spawner.clone()),
        };
        let mut handle = match team
            .spawn_foreground(options, spec, ctx.progress.clone())
            .await
        {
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
                match handle.promote_to_background(notify_peer).await {
                    PromoteOutcome::Promoted { name, .. } => {
                        let display = build_subagent_display(
                            summary,
                            format_promoted_preview(&name, handle.model()),
                            None,
                        );
                        let message = if will_notify {
                            format!(
                                "Moved subagent `{name}` to background. It will notify you when complete."
                            )
                        } else {
                            format!("Moved subagent `{name}` to background.")
                        };
                        return attach_display(ToolOutput::ok(message), display);
                    }
                    PromoteOutcome::AlreadyFinished => handle.wait().await,
                }
            }
        };
        foreground_output(result, summary, profile.as_deref())
    }

    async fn execute_foreground_direct(
        &self,
        ctx: &ToolContext,
        spec: SpawnSpec,
        description: Option<&str>,
    ) -> ToolOutput {
        let summary = subagent_summary(description, &spec.prompt);
        let profile = spec.profile.clone();
        let options = RunOptions::default().with_cancel(ctx.cancel.clone());
        let result = self
            .spawner
            .spawn_with_progress(spec, options, ctx.progress.clone())
            .await;
        foreground_output(result, summary, profile.as_deref())
    }

    fn build_description(&self) -> String {
        let mut description = "Delegate a self-contained task to a fresh subagent.".to_owned();

        let default_target = format_default_model_target(&self.spawner.default_model_summary());
        _ = write!(
            description,
            "\n\nIf neither the call nor its profile specifies `model`, the subagent inherits the active session model {default_target}."
        );

        if self.team.is_some() {
            description.push_str("\n\n");
            description.push_str(indoc! {"
                Background execution:
                - Explicitly set `background` on every call.
                - Prefer `background: true` for non-blocking delegation, research, or parallel work to return immediately with the assigned agent name and receive a completion notification by default (`notify_on_complete: true`).
                - Reserve `background: false` for strictly blocking steps that must finish and return their final response before you can continue.
                - Pass `persistent: true` (requires `background: true`) to keep a teammate alive for follow-up turns. Persistent teammates retain `send_message` and `list_peers` even with a restricted profile."
            });
        } else {
            description.push_str(
                "\n\nBackground execution: foreground only in this runtime (`background: true` and `persistent: true` are unavailable).",
            );
        }

        let model_keys = self.spawner.configured_model_keys();
        let described = self.spawner.profiles.iter().filter_map(|(name, profile)| {
            profile
                .description
                .as_deref()
                .map(|desc| (name, desc, profile))
        });
        for (index, (name, desc, profile)) in described.enumerate() {
            if index == 0 {
                description.push_str("\n\nAvailable profiles:");
            }
            _ = write!(description, "\n- {name}: {desc}");
            let meta = format_profile_metadata(profile, &model_keys);
            if !meta.is_empty() {
                _ = write!(description, " [{meta}]");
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
        let required: &[&str] = if self.team.is_some() {
            &["prompt", "background"]
        } else {
            &["prompt"]
        };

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
                        "description": "Whether to run asynchronously in the background. Prefer true for non-blocking delegation, research, or parallel work so the caller returns immediately with the assigned agent name. Reserve false for strictly blocking steps whose output is needed before continuing."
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
                "required": required,
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("description".to_owned()),
        }
    }

    fn supports_background(&self) -> bool {
        self.team.is_some()
    }

    fn is_parallel_safe(&self, _spec: &ToolSpec, arguments: &Value) -> bool {
        self.spawner
            .is_read_only_invocation(arguments, &self.spawner.tools)
    }

    fn display_summary(&self, _spec: &ToolSpec, arguments: &Value) -> Option<String> {
        subagent_summary(
            arguments.get("description").and_then(Value::as_str),
            arguments
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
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
        spec.pinned_context = profile.map(|p| p.skills.clone()).unwrap_or_default();
        spec.allowed_tools = intersect_allowed_tools(
            profile.and_then(|p| p.tools.as_deref()),
            parsed.allowed_tools,
        );
        spec.read_only = profile.is_some_and(|p| p.read_only);
        spec.max_turns = parsed
            .max_turns
            .or_else(|| profile.and_then(|p| p.max_turns));

        if background {
            return Ok(self
                .execute_background(
                    ctx,
                    spec,
                    persistent,
                    parsed.name,
                    parsed.description.as_deref(),
                    parsed.notify_on_complete,
                )
                .await);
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

        Ok(self
            .execute_foreground_direct(ctx, spec, parsed.description.as_deref())
            .await)
    }
}

impl AgentSpawner {
    /// Returns `true` when `arguments` describe a foreground, non-persistent `invoke_subagent`
    /// call whose effective tool set is provably read-only against `tools`.
    ///
    /// Returns `true` when neither `background` nor `persistent` is `true`, any named profile
    /// exists in this spawner, and either the resolved profile declares `read_only = true` or the
    /// effective `allowed_tools` (intersected with any profile `tools` list) is non-empty and
    /// every named tool is registered in `tools` with `read_only == true`.
    #[must_use]
    pub fn is_read_only_invocation(&self, arguments: &Value, tools: &ToolRegistry) -> bool {
        let Ok(parsed) = InvokeSubagentArgs::deserialize(arguments) else {
            return false;
        };
        if parsed.background == Some(true) || parsed.persistent == Some(true) {
            return false;
        }

        let profile = match parsed.profile.as_deref() {
            Some(raw) => {
                let name = raw.trim();
                if name.is_empty() {
                    return false;
                }
                let Some(found) = self.profiles.get(name) else {
                    return false;
                };
                Some(found)
            }
            None => None,
        };

        if profile.is_some_and(|p| p.read_only) {
            return true;
        }

        let effective_tools = intersect_allowed_tools(
            profile.and_then(|p| p.tools.as_deref()),
            parsed.allowed_tools,
        );
        let Some(effective_tools) = effective_tools else {
            return false;
        };
        !effective_tools.is_empty()
            && effective_tools.iter().all(|tool_name| {
                tools
                    .get(tool_name)
                    .is_some_and(|tool| tool.spec().read_only)
            })
    }
}

fn subagent_summary(description: Option<&str>, prompt: &str) -> Option<String> {
    description
        .and_then(sanitize_single_line)
        .or_else(|| sanitize_single_line(prompt))
}

fn format_background_preview(
    name: &str,
    profile: Option<&str>,
    model: Option<&str>,
    persistent: bool,
) -> String {
    let mut parts = Vec::with_capacity(4);
    parts.push(name.to_owned());
    if let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) {
        let redundant = name == profile
            || name
                .strip_prefix(profile)
                .is_some_and(|rest| rest.starts_with('-'));
        if !redundant {
            parts.push(profile.to_owned());
        }
    }
    if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) {
        parts.push(model.to_owned());
    }
    parts.push(if persistent { "teammate" } else { "background" }.to_owned());
    parts.join(" · ")
}

fn build_subagent_display(
    summary: Option<String>,
    preview: String,
    markdown_body: Option<&str>,
) -> Option<Value> {
    let mut display = ToolDisplay::default();
    if !preview.is_empty() {
        display = display.with_preview(preview);
    }
    if let Some(summary) = summary {
        display = display.with_summary(summary);
    }
    if let Some(body) = markdown_body
        && !body.trim().is_empty()
    {
        let (content, truncated, omitted_lines) =
            truncate_display_text(body, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        display = display.with_block(DisplayBlock::Markdown {
            title: None,
            content,
            truncated,
            omitted_lines,
        });
    }
    if display.is_empty() {
        return None;
    }
    serde_json::to_value(display).ok()
}

fn attach_display(mut output: ToolOutput, display: Option<Value>) -> ToolOutput {
    if let Some(value) = display {
        output = output.with_display(value);
    }
    output
}

fn format_promoted_preview(name: &str, model: &str) -> String {
    let mut parts = Vec::with_capacity(3);
    parts.push(name.to_owned());
    let model = model.trim();
    if !model.is_empty() {
        parts.push(model.to_owned());
    }
    parts.push("moved to background".to_owned());
    parts.join(" · ")
}

fn foreground_output(
    result: Result<SpawnResult, SpawnError>,
    summary: Option<String>,
    profile: Option<&str>,
) -> ToolOutput {
    let SpawnResult { text, model, .. } = match result {
        Ok(result) => result,
        Err(err) => return ToolOutput::error(err.to_string()),
    };
    let preview = format_foreground_preview(profile, &model, &text);
    let display = build_subagent_display(summary, preview, Some(&text));
    attach_display(ToolOutput::ok(text), display)
}

fn format_foreground_preview(profile: Option<&str>, model: &str, text: &str) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) {
        parts.push(profile.to_owned());
    }
    let model = model.trim();
    if !model.is_empty() {
        parts.push(model.to_owned());
    }
    match text.lines().count() {
        0 => {}
        1 => parts.push("1 line".to_owned()),
        n => parts.push(format!("{n} lines")),
    }
    parts.join(" · ")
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

fn format_profile_metadata(profile: &AgentProfile, model_keys: &[(String, String)]) -> String {
    let mut parts: Vec<String> = Vec::new();

    if profile.read_only {
        parts.push("read-only".to_owned());
    }
    if let Some(tools) = profile.tools.as_deref() {
        parts.push(format_profile_tools(tools));
    }

    if let Some(model) = profile.model.as_deref() {
        if let Some((_, provider)) = model_keys.iter().find(|(key, _)| key == model) {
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
        return "tool allowlist: none".to_owned();
    }
    let mut listed: Vec<_> = tools.iter().take(MAX_PROFILE_TOOLS).cloned().collect();
    if tools.len() > MAX_PROFILE_TOOLS {
        let remaining = tools.len() - MAX_PROFILE_TOOLS;
        listed.push(format!("... ({remaining} more)"));
    }
    let joined = listed.join(", ");
    format!("tool allowlist: {joined}")
}

fn derive_notify_peer(agent_id: Option<&str>) -> String {
    agent_id
        .map(str::trim)
        .and_then(peer_name_from_agent_id)
        .unwrap_or(ROOT_PEER_ID)
        .to_owned()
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
    use std::path::PathBuf;
    use std::sync::Arc;

    use indoc::indoc;
    use ox_protocol::display::{DisplayBlock, ToolDisplay};

    use super::{DefaultModelSummary, InvokeSubagentTool, format_default_model_target};
    use crate::catalog::ModelCatalog;
    use crate::client::{ReasoningEffort, Wire};
    use crate::config::{AgentProfile, ProviderWire};
    use crate::subagent::tests::{test_model, test_target};
    use crate::subagent::{AgentSpawner, ConfigModelResolver, ModelResolution, TeamHandle};
    use crate::test_support::{
        ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, test_provider_config, text_turn_with_usage,
    };
    use crate::tools::{Tool as _, ToolContext, ToolRegistry};

    #[test]
    fn invoke_subagent_spec_documents_default_model_routing_and_dynamic_switch() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

        let fallback_spawner =
            AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL);
        let fallback_desc = InvokeSubagentTool::new(fallback_spawner).spec().description;
        assert!(
            fallback_desc.contains(&format!(
                "inherits the active session model `{TEST_MODEL}`."
            )),
            "unexpected fallback description: {fallback_desc}"
        );

        let default_target = test_target(&wire, TEST_MODEL, "openai", ModelResolution::Inherited);
        let models = BTreeMap::from([
            ("main".to_owned(), test_model("primary", TEST_MODEL)),
            ("alt".to_owned(), test_model("secondary", TEST_MODEL_ALT)),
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
            initial_desc.contains(&format!("`main` (`{TEST_MODEL}`, provider: primary)")),
            "unexpected initial description: {initial_desc}"
        );

        let switched_target = test_target(
            &wire,
            TEST_MODEL_ALT,
            "anthropic",
            ModelResolution::ConfiguredKey {
                key: "alt".to_owned(),
                provider_alias: "secondary".to_owned(),
            },
        );
        resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

        let switched_desc = tool.spec().description;
        assert!(
            switched_desc.contains(&format!("`alt` (`{TEST_MODEL_ALT}`, provider: secondary)")),
            "unexpected switched description: {switched_desc}"
        );
    }

    #[test]
    fn invoke_subagent_spec_documents_background_guidance_by_team_support() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);

        let fg_spec = InvokeSubagentTool::new(spawner.clone()).spec();
        assert!(fg_spec.description.contains("foreground only"));
        assert!(!fg_spec.description.contains("`notify_on_complete: true`"));
        assert_eq!(
            fg_spec.input_schema["required"],
            serde_json::json!(["prompt"])
        );

        let team = Arc::new(TeamHandle::new(spawner.clone()));
        let team_spec = InvokeSubagentTool::with_team(spawner, team).spec();
        assert!(!team_spec.description.contains("foreground only"));
        assert!(team_spec.description.contains("`background: true`"));
        assert!(team_spec.description.contains("`background: false`"));
        assert!(team_spec.description.contains("`notify_on_complete: true`"));
        assert!(team_spec.description.contains("`persistent: true`"));
        assert!(team_spec.description.contains("`send_message`"));
        assert!(team_spec.description.contains("`list_peers`"));
        assert_eq!(
            team_spec.input_schema["required"],
            serde_json::json!(["prompt", "background"])
        );
    }

    #[test]
    fn invoke_subagent_spec_annotates_profile_metadata_and_hides_without_description() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let default_target = test_target(&wire, TEST_MODEL, "openai", ModelResolution::Inherited);
        let models = BTreeMap::from([("fast".to_owned(), test_model("secondary", TEST_MODEL_ALT))]);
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

        let profile = |prefix: &str| desc.lines().find(|line| line.starts_with(prefix)).unwrap();
        let explorer = profile("- explorer:");
        assert!(explorer.contains("read-only"));
        assert!(explorer.contains("model: fast"));
        assert!(explorer.contains("provider: secondary"));
        assert!(explorer.contains("effort: low"));
        assert!(explorer.contains("max_turns: 8"));

        let inspector = profile("- inspector:");
        assert!(inspector.contains("read-only"));
        assert!(inspector.contains("tool allowlist: read"));

        let many = profile("- many:");
        assert!(many.contains("tool_11"));
        assert!(many.contains("3 more"));
        assert!(!many.contains("tool_12"));
        assert!(many.contains("model: raw-wire"));

        assert!(profile("- no-tools:").contains("tool allowlist: none"));
        assert!(desc.lines().any(|line| line == "- plain: Plain helper"));
        assert!(!desc.contains("hidden"));
    }

    #[test]
    fn invoke_subagent_spec_clarifies_model_and_lists_available_model_keys() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let default_target = test_target(&wire, TEST_MODEL, "openai", ModelResolution::Inherited);
        let providers = BTreeMap::from([(
            "primary".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let mut models = BTreeMap::new();
        for idx in 0..22 {
            models.insert(
                format!("model-{idx:02}"),
                test_model("primary", &format!("wire-model-{idx:02}")),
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

    #[test]
    fn invoke_subagent_display_summary_prefers_description_over_prompt() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
        let tool = InvokeSubagentTool::new(spawner);
        let spec = tool.spec();
        assert_eq!(spec.display_arg.as_deref(), Some("description"));

        let with_desc = serde_json::json!({
            "description": "Audit auth module",
            "prompt": "Inspect every auth handler in detail",
        });

        let blank_desc = serde_json::json!({
            "description": "   ",
            "prompt": "Inspect every auth handler in detail",
        });

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(tool));
        assert_eq!(
            registry
                .display_summary(super::INVOKE_SUBAGENT_TOOL_NAME, &with_desc)
                .as_deref(),
            Some("Audit auth module")
        );
        assert_eq!(
            registry
                .display_summary(super::INVOKE_SUBAGENT_TOOL_NAME, &blank_desc)
                .as_deref(),
            Some("Inspect every auth handler in detail")
        );
    }

    #[tokio::test]
    async fn invoke_subagent_attaches_structured_display_for_foreground_and_background() {
        let findings = indoc! {"
            # Findings

            - Item 1
            - Item 2"
        };
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
            text_turn_with_usage(findings, 4, 2),
            text_turn_with_usage("bg done", 2, 1),
            text_turn_with_usage("bg 2", 2, 1),
        ]));
        let profiles = Arc::new(BTreeMap::from([(
            "reviewer".to_owned(),
            AgentProfile {
                description: Some("Code reviewer".into()),
                read_only: true,
                ..AgentProfile::default()
            },
        )]));
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
            .with_profiles(profiles);

        let fg_tool = InvokeSubagentTool::new(spawner.clone());
        let ctx = ToolContext::new(PathBuf::from("/tmp"));
        let fg_out = fg_tool
            .execute(
                &ctx,
                serde_json::json!({
                    "prompt": "Review the diff",
                    "description": "Review diff",
                    "profile": "reviewer",
                }),
            )
            .await
            .expect("foreground execute");
        assert!(!fg_out.is_error);
        let fg_display: ToolDisplay =
            serde_json::from_value(fg_out.display.expect("foreground display payload"))
                .expect("parse foreground ToolDisplay");
        assert_eq!(fg_display.summary.as_deref(), Some("Review diff"));
        assert_eq!(
            fg_display.preview.as_deref(),
            Some(format!("reviewer · {TEST_MODEL} · 4 lines").as_str())
        );
        assert_eq!(
            fg_display.blocks,
            vec![DisplayBlock::Markdown {
                title: None,
                content: findings.into(),
                truncated: false,
                omitted_lines: None,
            }]
        );

        let team = Arc::new(TeamHandle::new(spawner.clone()));
        let bg_tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));

        let auto_bg = bg_tool
            .execute(
                &ctx,
                serde_json::json!({
                    "prompt": "Audit auth",
                    "profile": "reviewer",
                    "background": true,
                }),
            )
            .await
            .expect("auto-named background execute");
        let auto_display: ToolDisplay =
            serde_json::from_value(auto_bg.display.expect("auto bg display"))
                .expect("parse auto bg ToolDisplay");
        assert_eq!(auto_display.summary.as_deref(), Some("Audit auth"));
        assert_eq!(
            auto_display.preview.as_deref(),
            Some(format!("reviewer-1 · {TEST_MODEL} · background").as_str())
        );
        assert_eq!(auto_display.blocks, []);

        let custom_bg = bg_tool
            .execute(
                &ctx,
                serde_json::json!({
                    "prompt": "Audit auth",
                    "description": "Security pass",
                    "profile": "reviewer",
                    "name": "sec-lead",
                    "persistent": true,
                }),
            )
            .await
            .expect("custom-named teammate execute");
        let custom_display: ToolDisplay =
            serde_json::from_value(custom_bg.display.expect("custom bg display"))
                .expect("parse custom bg ToolDisplay");
        assert_eq!(custom_display.summary.as_deref(), Some("Security pass"));
        assert_eq!(
            custom_display.preview.as_deref(),
            Some(format!("sec-lead · reviewer · {TEST_MODEL} · teammate").as_str())
        );
        assert_eq!(custom_display.blocks, []);

        _ = team.shutdown_all().await;
    }
}
