//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::{Value, json};

use ox_core::client::Wire;
use ox_core::hooks::{HookConfig, HookInput, HookRunner, PermissionDecision};
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::plugin::{
    HOST_METHOD_LOG, HostAskPermissionResult, HostCallback, HostInvokeToolResult, HostLogLevel,
    HostLogParams, HostRequest, PluginClient, PluginConfig, PromptSectionsParams, RpcError,
    register_plugin_tools,
};
use ox_core::prompt::{PromptSection, SystemPromptBuilder};
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};

pub(crate) struct WorkspaceHostCallback {
    workdir: PathBuf,
    hooks: OnceLock<HookRunner>,
    tools: OnceLock<Arc<ToolRegistry>>,
}

impl WorkspaceHostCallback {
    pub(crate) fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            hooks: OnceLock::new(),
            tools: OnceLock::new(),
        }
    }

    pub(crate) fn set_hooks(&self, hooks: HookRunner) {
        _ = self.hooks.set(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        _ = self.tools.set(tools);
    }
}

fn emit_plugin_log(params: &HostLogParams) {
    let target = params.target.as_deref().unwrap_or("plugin");
    match params.level {
        HostLogLevel::Trace => tracing::trace!(target, message = %params.message, "plugin log"),
        HostLogLevel::Debug => tracing::debug!(target, message = %params.message, "plugin log"),
        HostLogLevel::Info => tracing::info!(target, message = %params.message, "plugin log"),
        HostLogLevel::Warn => tracing::warn!(target, message = %params.message, "plugin log"),
        HostLogLevel::Error => tracing::error!(target, message = %params.message, "plugin log"),
    }
}

#[async_trait]
impl HostCallback for WorkspaceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::Log(log_params)) => {
                emit_plugin_log(&log_params);
                Ok(json!({}))
            }

            Some(HostRequest::AskPermission(perm)) => {
                let outcome = if let Some(hooks) = self.hooks.get() {
                    let input = HookInput::permission_request(
                        &self.workdir,
                        perm.tool_name,
                        perm.arguments,
                        perm.reason,
                    );
                    hooks.evaluate_permission(&input).await
                } else {
                    None
                };
                let result = match outcome {
                    Some(outcome) => HostAskPermissionResult {
                        decision: outcome.decision,
                        reason: outcome.reason,
                    },

                    None => HostAskPermissionResult {
                        decision: PermissionDecision::Ask,
                        reason: None,
                    },
                };
                serde_json::to_value(result).map_err(|err| {
                    RpcError::new(
                        -32603,
                        format!("failed to serialize permission result: {err}"),
                    )
                })
            }

            Some(HostRequest::InvokeTool(invoke)) => {
                let Some(tools) = self.tools.get() else {
                    return Err(RpcError::new(-32603, "tool registry is not initialized"));
                };
                let Some(tool) = tools.get(&invoke.name) else {
                    return Err(RpcError::invalid_params(format!(
                        "tool not found: {}",
                        invoke.name
                    )));
                };
                let ctx = ToolContext::new(&self.workdir);
                let result = match tool.execute(&ctx, invoke.arguments).await {
                    Ok(output) => HostInvokeToolResult {
                        content: output.content,
                        is_error: output.is_error,
                    },

                    Err(err) => HostInvokeToolResult {
                        content: err.to_string(),
                        is_error: true,
                    },
                };
                serde_json::to_value(result).map_err(|err| {
                    RpcError::new(-32603, format!("failed to serialize tool result: {err}"))
                })
            }

            Some(HostRequest::Complete(_)) | None => Err(RpcError::method_not_found(method)),
        }
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        if method == HOST_METHOD_LOG
            && let Ok(log_params) = serde_json::from_value::<HostLogParams>(params)
        {
            emit_plugin_log(&log_params);
        }
    }
}

pub(crate) async fn spawn_plugins(
    plugins: &[PluginConfig],
    callback: Arc<dyn HostCallback>,
) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());

    for plugin_cfg in plugins {
        let client = PluginClient::spawn(plugin_cfg, Arc::clone(&callback))
            .await
            .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name))?;
        clients.push(Arc::new(client));
    }

    Ok(clients)
}

pub(crate) async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    for client in clients {
        _ = client.shutdown().await;
    }
}

pub(crate) fn build_tool_registry(
    plugins: &[Arc<PluginClient>],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: &HookRunner,
) -> Arc<ToolRegistry> {
    let mut base_registry = ToolRegistry::with_defaults();
    for client in plugins {
        register_plugin_tools(&mut base_registry, client);
    }

    if !skills.is_empty() {
        base_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(skills))));
    }

    let base_tools = Arc::new(base_registry);
    let spawner = AgentSpawner::new(Arc::clone(wire), Arc::clone(&base_tools), wire_model)
        .with_max_turns(max_turns)
        .with_hooks(hooks.clone());

    let mut root_registry = ToolRegistry::new();
    for spec in base_tools.specs() {
        if let Some(tool) = base_tools.get(&spec.name) {
            root_registry.register(tool);
        }
    }
    root_registry.register(Arc::new(InvokeSubagentTool::new(spawner)));

    Arc::new(root_registry)
}

pub(crate) async fn build_tools_and_plugins(
    workdir: &Path,
    plugins: &[PluginConfig],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: Vec<HookConfig>,
) -> Result<(Arc<ToolRegistry>, HookRunner, Vec<Arc<PluginClient>>)> {
    let callback = Arc::new(WorkspaceHostCallback::new(workdir.to_path_buf()));
    let host_callback: Arc<dyn HostCallback> = callback.clone();
    let clients = spawn_plugins(plugins, host_callback).await?;
    let hook_runner = HookRunner::new(hooks).with_plugins(clients.clone());
    callback.set_hooks(hook_runner.clone());
    let tools = build_tool_registry(&clients, skills, wire, wire_model, max_turns, &hook_runner);
    callback.set_tools(Arc::clone(&tools));
    Ok((tools, hook_runner, clients))
}

pub(crate) async fn collect_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
) -> Vec<PromptSection> {
    let params = PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
    };
    let mut sections = Vec::new();
    for client in plugins {
        match client.prompt_sections(&params).await {
            Ok(plugin_sections) => sections.extend(plugin_sections),

            Err(err) => {
                tracing::warn!(
                    plugin = %client.manifest().name,
                    error = %err,
                    "failed to query plugin prompt sections, falling back to manifest"
                );
                sections.extend(client.manifest().prompt_sections.iter().cloned());
            }
        }
    }
    sections
}

pub(crate) fn resolve_workspace_trust(
    workdir: &Path,
    trust_flag: bool,
    interactive: bool,
) -> TrustDecision {
    if trust_flag {
        return TrustDecision::Allowed;
    }

    let Ok(mut store) = TrustStore::load_default() else {
        return TrustDecision::Untrusted;
    };

    let should_prompt =
        interactive && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    resolve_workspace_trust_in_store(
        &mut store,
        workdir,
        should_prompt,
        std::io::stdin().lock(),
        std::io::stderr().lock(),
    )
}

fn resolve_workspace_trust_in_store(
    store: &mut TrustStore,
    workdir: &Path,
    prompt_user: bool,
    mut reader: impl std::io::BufRead,
    mut writer: impl std::io::Write,
) -> TrustDecision {
    if matches!(store.gate_project(workdir), Ok(TrustDecision::Allowed)) {
        return TrustDecision::Allowed;
    }

    if prompt_user {
        _ = write!(
            writer,
            "Trust workspace {} to load project-local skills and prompt overrides? [y/N] ",
            workdir.display()
        );
        _ = writer.flush();
        let mut response = String::new();
        if reader.read_line(&mut response).is_ok() {
            let trimmed = response.trim();
            if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
                if store.trust(workdir).is_ok() {
                    _ = store.save();
                }
                return TrustDecision::Allowed;
            }
        }
    }

    TrustDecision::Untrusted
}

pub(crate) fn discover_skills(workdir: &Path, trust: TrustDecision) -> Arc<SkillRegistry> {
    let roots = match trust {
        TrustDecision::Allowed => SkillRegistry::default_roots(workdir),
        TrustDecision::Untrusted => SkillRegistry::default_roots(workdir)
            .into_iter()
            .filter(|root| !root.starts_with(workdir))
            .collect(),
    };
    Arc::new(SkillRegistry::discover(&roots))
}

pub(crate) fn build_system_prompt(
    explicit_system: Option<&str>,
    workdir: &Path,
    memory_cfg: &MemoryConfig,
    skills: &SkillRegistry,
    plugin_sections: &[PromptSection],
    trust: TrustDecision,
) -> Result<Option<String>> {
    let mut builder = SystemPromptBuilder::new();

    if let Some(instructions) = explicit_system
        && !instructions.trim().is_empty()
    {
        builder = builder.with_section("instructions", instructions);
    }

    if let Ok(store) = MemoryStore::resolve(workdir, memory_cfg)
        && (trust == TrustDecision::Allowed || !store.dir().starts_with(workdir))
        && let Some(memory) = store.prompt_section()
    {
        builder = builder.with_section("memory", memory);
    }

    if let Some(skill_index) = skills.prompt_index() {
        builder = builder.with_section("skills", skill_index);
    }

    builder.extend_sections(plugin_sections.iter().cloned());

    if trust == TrustDecision::Allowed {
        builder.apply_overrides_from_dir(workdir.join(".ox").join("prompts"))?;
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rendered))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::stream;
    use indoc::indoc;
    use tempfile::TempDir;

    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::{ClientError, EventStream, Request, Wire};
    use ox_core::memory::MemoryConfig;
    use ox_core::trust::{TrustDecision, TrustStore};

    use super::{
        build_system_prompt, build_tools_and_plugins, discover_skills,
        resolve_workspace_trust_in_store,
    };

    struct EmptyWire;

    #[async_trait]
    impl Wire for EmptyWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            Ok(Box::pin(stream::empty()))
        }
    }

    #[test]
    fn build_system_prompt_assembles_instructions_memory_skills_and_trust_gated_overrides() {
        let dir = TempDir::new().expect("create temp workspace");
        let memory_dir = dir.path().join(".ox").join("memory");
        std::fs::create_dir_all(&memory_dir).expect("create memory dir");
        std::fs::write(memory_dir.join("MEMORY.md"), "- Remember clippy rules\n")
            .expect("write MEMORY.md");

        let skill_dir = dir.path().join(".ox").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: demo
                description: Demo skill
                ---
                Use demo instructions.
            "},
        )
        .expect("write SKILL.md");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("instructions.md"), "Overridden base")
            .expect("write prompt override");

        let memory_cfg = MemoryConfig {
            mode: ox_core::memory::MemoryMode::Local,
            dir: None,
        };

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &trusted_skills,
            &[],
            TrustDecision::Allowed,
        )
        .expect("build trusted system prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains("Overridden base"));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("Remember clippy rules"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &untrusted_skills,
            &[],
            TrustDecision::Untrusted,
        )
        .expect("build untrusted system prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Base instructions"));
        assert!(!untrusted_prompt.contains("Overridden base"));
        assert!(!untrusted_prompt.contains("Remember clippy rules"));
    }

    #[test]
    fn resolve_workspace_trust_in_store_prompts_and_persists_approval() {
        let dir = TempDir::new().expect("create temp workspace");
        let trust_file = dir.path().join("trusted.toml");
        let mut store = TrustStore::load(&trust_file).expect("load empty trust store");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                false,
                std::io::Cursor::new(b""),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert_eq!(out, b"");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"n\n"),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert!(
            String::from_utf8(out)
                .expect("utf8")
                .contains("Trust workspace")
        );

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"y\n"),
                &mut out,
            ),
            TrustDecision::Allowed
        );
        assert!(store.is_trusted(dir.path()).expect("check trust"));

        let reloaded = TrustStore::load(&trust_file).expect("reload trust store");
        assert!(reloaded.is_trusted(dir.path()).expect("persisted trust"));
    }

    #[tokio::test]
    async fn build_tools_and_plugins_registers_subagent_and_load_skill_tools() {
        let dir = TempDir::new().expect("create temp dir");
        let skill_dir = dir.path().join(".ox").join("skills").join("helper");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: helper
                description: Helper skill
                ---
                Help body.
            "},
        )
        .expect("write SKILL.md");

        let skills = discover_skills(dir.path(), TrustDecision::Allowed);
        let wire: Arc<dyn Wire> = Arc::new(EmptyWire);
        let (tools, _hooks, plugins) = build_tools_and_plugins(
            dir.path(),
            &[],
            &skills,
            &wire,
            "gemini-4-hydrogen",
            DEFAULT_MAX_TURNS,
            Vec::new(),
        )
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_some());
    }
}
