//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

use std::io::IsTerminal as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use ox_core::client::Wire;
use ox_core::hooks::HookRunner;
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginConfig, register_plugin_tools,
};
use ox_core::prompt::SystemPromptBuilder;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::ToolRegistry;
use ox_core::trust::{TrustDecision, TrustStore};

pub(crate) async fn spawn_plugins(plugins: &[PluginConfig]) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());
    let callback: Arc<dyn HostCallback> = Arc::new(NoopHostCallback);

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
    plugins: &[PluginConfig],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: &HookRunner,
) -> Result<(Arc<ToolRegistry>, Vec<Arc<PluginClient>>)> {
    let clients = spawn_plugins(plugins).await?;
    let tools = build_tool_registry(&clients, skills, wire, wire_model, max_turns, hooks);
    Ok((tools, clients))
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
    use ox_core::hooks::HookRunner;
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
        let hooks = HookRunner::new(Vec::new());
        let (tools, plugins) = build_tools_and_plugins(
            &[],
            &skills,
            &wire,
            "gemini-4-hydrogen",
            DEFAULT_MAX_TURNS,
            &hooks,
        )
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_some());
    }
}
