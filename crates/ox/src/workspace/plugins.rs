//! Plugin lifecycle, tool registry construction, and attachment resolver wiring.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use ox_core::agent::Agent;
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::plugin::{
    HostCallback, PluginClient, PluginConfig, PluginHint, PluginManager, PromptSectionsParams,
    register_plugin_tools, resolve_plugin_binary_in,
};
use ox_core::prompt::PromptSection;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::ToolRegistry;
use ox_core::trust::TrustDecision;
use ox_core::xdg;
use serde_json::Value;
use tokio::sync::mpsc;

use super::callback::{ScopedHostCallback, WorkspaceHostCallback};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoEnablePolicy {
    Always,
    WhenMcpConfigured,
}

#[derive(Clone, Copy)]
struct OfficialPluginSpec {
    name: &'static str,
    binary: &'static str,
    policy: AutoEnablePolicy,
    default_timeout_ms: Option<u64>,
}

const OFFICIAL_PLUGINS: &[OfficialPluginSpec] = &[
    OfficialPluginSpec {
        name: "compaction",
        binary: "ox-plugin-compaction",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "stats",
        binary: "ox-plugin-stats",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "tools",
        binary: "ox-plugin-tools",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: Some(0),
    },
    OfficialPluginSpec {
        name: "mcp",
        binary: "ox-plugin-mcp",
        policy: AutoEnablePolicy::WhenMcpConfigured,
        default_timeout_ms: None,
    },
];

struct PluginDiscoveryContext<'a> {
    workdir: &'a Path,
    trust: TrustDecision,
    exe_dir: Option<&'a Path>,
    path_env: Option<&'a OsStr>,
    xdg_config_home: Option<&'a Path>,
}

pub(crate) fn resolve_effective_plugins(
    configured: &[PluginConfig],
    workdir: &Path,
    trust: TrustDecision,
) -> Vec<PluginConfig> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let xdg_config_home = xdg::config_home();
    let ctx = PluginDiscoveryContext {
        workdir,
        trust,
        exe_dir: exe_dir.as_deref(),
        path_env: path_env.as_deref(),
        xdg_config_home: xdg_config_home.as_deref(),
    };
    resolve_effective_plugins_with_ctx(configured, &ctx)
}

fn resolve_effective_plugins_with_ctx(
    configured: &[PluginConfig],
    ctx: &PluginDiscoveryContext<'_>,
) -> Vec<PluginConfig> {
    let mut folded = fold_configured_plugins(configured);
    let mut effective = Vec::with_capacity(OFFICIAL_PLUGINS.len() + folded.len());

    for spec in OFFICIAL_PLUGINS {
        let mut user_entry = take_folded_plugin(&mut folded, spec.name);
        if user_entry
            .as_ref()
            .is_some_and(|entry| entry.enabled == Some(false))
        {
            continue;
        }
        if let Some(mut entry) = user_entry.take_if(|entry| !entry.command.is_empty()) {
            if entry.timeout_ms.is_none() {
                entry.timeout_ms = spec.default_timeout_ms;
            }
            effective.push(entry);
            continue;
        }

        let discovered_mcp_config = match spec.policy {
            AutoEnablePolicy::Always => None,

            AutoEnablePolicy::WhenMcpConfigured => {
                let discovered = discover_mcp_config(ctx);
                let active = discovered.is_some()
                    || user_entry.as_ref().is_some_and(|entry| {
                        entry.enabled == Some(true) || is_non_empty_config(&entry.config)
                    });
                if !active {
                    continue;
                }
                discovered
            }
        };

        let Some(binary_path) = resolve_plugin_binary_in(spec.binary, ctx.exe_dir, ctx.path_env)
        else {
            if user_entry.is_some() {
                tracing::warn!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found; skipping configured override"
                );
            } else {
                tracing::debug!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found; skipping auto-enable"
                );
            }
            continue;
        };

        let mut command = vec![binary_path.to_string_lossy().into_owned()];
        if let Some(mcp_path) = discovered_mcp_config {
            command.push("--config".to_owned());
            command.push(mcp_path.to_string_lossy().into_owned());
        }

        let resolved = match user_entry {
            Some(mut entry) => {
                entry.command = command;
                if entry.timeout_ms.is_none() {
                    entry.timeout_ms = spec.default_timeout_ms;
                }
                entry
            }

            None => PluginConfig {
                name: spec.name.to_owned(),
                command,
                enabled: None,
                timeout_ms: spec.default_timeout_ms,
                env: BTreeMap::new(),
                config: Value::Null,
            },
        };
        effective.push(resolved);
    }

    for entry in folded {
        if entry.is_enabled() {
            effective.push(entry);
        }
    }

    effective
}

fn fold_configured_plugins(configured: &[PluginConfig]) -> Vec<PluginConfig> {
    let mut folded: Vec<PluginConfig> = Vec::with_capacity(configured.len());
    for cfg in configured {
        if let Some(existing) = folded.iter_mut().find(|entry| entry.name == cfg.name) {
            if !cfg.command.is_empty() {
                existing.command.clone_from(&cfg.command);
            }
            if cfg.enabled.is_some() {
                existing.enabled = cfg.enabled;
            }
            if cfg.timeout_ms.is_some() {
                existing.timeout_ms = cfg.timeout_ms;
            }
            existing
                .env
                .extend(cfg.env.iter().map(|(k, v)| (k.clone(), v.clone())));
            if !cfg.config.is_null() {
                existing.config.clone_from(&cfg.config);
            }
        } else {
            folded.push(cfg.clone());
        }
    }
    folded
}

fn take_folded_plugin(folded: &mut Vec<PluginConfig>, name: &str) -> Option<PluginConfig> {
    let idx = folded.iter().position(|entry| entry.name == name)?;
    Some(folded.remove(idx))
}

fn discover_mcp_config(ctx: &PluginDiscoveryContext<'_>) -> Option<PathBuf> {
    let trusted_project_dir =
        (ctx.trust == TrustDecision::Allowed).then(|| ctx.workdir.join(".ox"));
    let xdg_dir = ctx.xdg_config_home.map(|home| home.join("ox"));

    for dir in [trusted_project_dir, xdg_dir].into_iter().flatten() {
        for filename in ["mcp.toml", "mcp.json"] {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_non_empty_config(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ToolRegistryParams<'a> {
    pub(crate) plugins: &'a [Arc<PluginClient>],
    pub(crate) skills: &'a Arc<SkillRegistry>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: usize,
    pub(crate) hooks: &'a HookRunner,
}

pub(crate) struct ToolsAndPluginsParams<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) plugins: &'a [PluginConfig],
    pub(crate) skills: &'a Arc<SkillRegistry>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: usize,
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) state_db_path: Option<&'a Path>,
    pub(crate) hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
}

pub(crate) async fn build_tools_and_plugins(
    params: ToolsAndPluginsParams<'_>,
) -> Result<(Arc<ToolRegistry>, HookRunner, Vec<Arc<PluginClient>>)> {
    let (callback, hook_runner, clients) = spawn_plugins_and_hooks(
        params.workdir,
        params.plugins,
        params.hooks,
        params.state_db_path,
        params.wire,
        params.wire_model,
    )
    .await?;
    if let Some(tx) = params.hint_tx {
        callback.set_hint_sender(tx);
    }
    let tools = build_tool_registry(ToolRegistryParams {
        plugins: &clients,
        skills: params.skills,
        wire: params.wire,
        wire_model: params.wire_model,
        max_turns: params.max_turns,
        hooks: &hook_runner,
    });
    callback.set_tools(Arc::clone(&tools));
    Ok((tools, hook_runner, clients))
}

pub(crate) async fn spawn_plugins_and_hooks(
    workdir: &Path,
    plugins: &[PluginConfig],
    hooks: Vec<HookConfig>,
    state_db_path: Option<&Path>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
) -> Result<(
    Arc<WorkspaceHostCallback>,
    HookRunner,
    Vec<Arc<PluginClient>>,
)> {
    let callback = Arc::new(WorkspaceHostCallback::new(workdir.to_path_buf()));
    callback.set_completion(Arc::clone(wire), wire_model.to_owned());
    let clients = spawn_plugins(plugins, Arc::clone(&callback), state_db_path).await?;
    let hook_runner = HookRunner::new(hooks).with_plugins(clients.clone());
    callback.set_hooks(hook_runner.clone());
    Ok((callback, hook_runner, clients))
}

pub(crate) async fn spawn_plugins(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    state_db_path: Option<&Path>,
) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());

    for plugin_cfg in plugins {
        if !plugin_cfg.is_enabled() {
            continue;
        }
        let scoped: Arc<dyn HostCallback> = Arc::new(ScopedHostCallback {
            plugin_name: plugin_cfg.name.clone(),
            inner: Arc::clone(&callback),
        });
        match PluginClient::spawn(plugin_cfg, scoped, state_db_path).await {
            Ok(client) => clients.push(Arc::new(client)),

            Err(err) => {
                shutdown_plugins(&clients).await;
                return Err(err)
                    .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name));
            }
        }
    }

    Ok(clients)
}

pub(crate) async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    for client in clients {
        _ = client.shutdown().await;
    }
}

pub(crate) fn build_tool_registry(params: ToolRegistryParams<'_>) -> Arc<ToolRegistry> {
    let mut base_registry = ToolRegistry::new();
    for client in params.plugins {
        register_plugin_tools(&mut base_registry, client);
    }

    if !params.skills.is_empty() {
        base_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(params.skills))));
    }

    let base_tools = Arc::new(base_registry);
    let spawner = AgentSpawner::new(
        Arc::clone(params.wire),
        Arc::clone(&base_tools),
        params.wire_model,
    )
    .with_max_turns(params.max_turns)
    .with_hooks(params.hooks.clone());

    let mut root_registry = (*base_tools).clone();
    root_registry.register(Arc::new(InvokeSubagentTool::new(spawner)));

    Arc::new(root_registry)
}

pub(crate) fn build_attachment_resolver(
    attachments_cfg: AttachmentsConfig,
    catalog_model: Option<CatalogModel>,
    plugins: &[Arc<PluginClient>],
) -> Option<Arc<AttachmentResolver>> {
    let model = catalog_model?;
    let mut resolver = AttachmentResolver::new(attachments_cfg, model);
    if !plugins.is_empty() {
        resolver = resolver.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())));
    }
    Some(Arc::new(resolver))
}

pub(crate) fn attach_optional_plugins(agent: Agent, plugins: &[Arc<PluginClient>]) -> Agent {
    if plugins.is_empty() {
        agent
    } else {
        agent.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())))
    }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::stream;
    use indoc::indoc;
    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::{ClientError, EventStream, Request, Wire};
    use ox_core::memory::MemoryConfig;
    use ox_core::plugin::{HostCallback, PluginConfig, PluginManifest};
    use ox_core::prompt::PromptSection;
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply, TEST_MODEL};
    use ox_core::trust::TrustDecision;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        ToolsAndPluginsParams, build_tools_and_plugins, collect_plugin_prompt_sections,
        shutdown_plugins, spawn_plugins,
    };
    use crate::workspace::callback::WorkspaceHostCallback;
    use crate::workspace::prompt::{SystemPromptInputs, build_system_prompt, discover_skills};

    #[test]
    fn resolve_effective_plugins_prefers_sibling_exe_dir_over_path_and_skips_missing() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let path_dir = TempDir::new().expect("path dir");

        let sibling_compaction = write_executable(exe_dir.path(), "ox-plugin-compaction");
        _ = write_executable(path_dir.path(), "ox-plugin-compaction");
        let path_stats = write_executable(path_dir.path(), "ox-plugin-stats");
        _ = write_executable(exe_dir.path(), "ox-plugin-evil");
        _ = write_executable(path_dir.path(), "ox-plugin-evil");

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: Some(path_dir.path().as_os_str()),
            xdg_config_home: None,
        };

        let resolved = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].name, "compaction");
        assert_eq!(
            resolved[0].command,
            vec![sibling_compaction.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[1].name, "stats");
        assert_eq!(
            resolved[1].command,
            vec![path_stats.to_string_lossy().into_owned()]
        );

        let empty_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: None,
            path_env: None,
            xdg_config_home: None,
        };
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &empty_ctx),
            []
        );

        let relative_path_env =
            std::env::join_paths([Path::new(""), Path::new("."), Path::new("./bin")])
                .expect("join relative PATH entries");
        let relative_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: None,
            path_env: Some(relative_path_env.as_os_str()),
            xdg_config_home: None,
        };
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &relative_ctx),
            []
        );

        let mixed_path_env = std::env::join_paths([Path::new(""), Path::new("."), path_dir.path()])
            .expect("join mixed PATH entries");
        assert_eq!(
            ox_core::plugin::resolve_plugin_binary_in(
                "ox-plugin-stats",
                None,
                Some(mixed_path_env.as_os_str()),
            ),
            Some(path_stats)
        );
    }

    #[test]
    fn resolve_effective_plugins_supports_opt_out_config_only_and_explicit_command() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let compaction_bin = write_executable(exe_dir.path(), "ox-plugin-compaction");
        _ = write_executable(exe_dir.path(), "ox-plugin-stats");

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let configured = vec![
            PluginConfig {
                enabled: Some(false),
                ..plugin_entry("stats")
            },
            PluginConfig {
                timeout_ms: Some(45_000),
                env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                config: json!({ "max_tokens": 2048 }),
                ..plugin_entry("compaction")
            },
            PluginConfig {
                env: BTreeMap::from([("B".to_owned(), "2".to_owned())]),
                ..plugin_entry("compaction")
            },
            PluginConfig {
                command: vec!["/custom/mcp".to_owned()],
                ..plugin_entry("mcp")
            },
            PluginConfig {
                enabled: Some(false),
                command: vec!["/custom/disabled".to_owned()],
                ..plugin_entry("disabled-custom")
            },
            PluginConfig {
                command: Vec::new(),
                ..plugin_entry("broken-custom")
            },
        ];

        let resolved = super::resolve_effective_plugins_with_ctx(&configured, &ctx);
        let names: Vec<&str> = resolved.iter().map(|cfg| cfg.name.as_str()).collect();
        assert_eq!(names, vec!["compaction", "mcp", "broken-custom"]);

        assert_eq!(
            resolved[0].command,
            vec![compaction_bin.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[0].timeout_ms, Some(45_000));
        assert_eq!(resolved[0].env.get("A").map(String::as_str), Some("1"));
        assert_eq!(resolved[0].env.get("B").map(String::as_str), Some("2"));
        assert_eq!(resolved[0].config, json!({ "max_tokens": 2048 }));

        assert_eq!(resolved[1].command, vec!["/custom/mcp"]);
        assert_eq!(resolved[2].command, Vec::<String>::new());
    }

    #[test]
    fn resolve_effective_plugins_gates_mcp_on_trust_config_files_inline_config_and_enabled() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let xdg_dir = TempDir::new().expect("xdg dir");
        let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");
        let mcp_bin_str = mcp_bin.to_string_lossy().into_owned();

        let base_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: Some(xdg_dir.path()),
        };

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let project_ox = workdir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        let project_mcp = project_ox.join("mcp.toml");
        std::fs::write(&project_mcp, "[servers]\n").expect("write project mcp.toml");

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let trusted_ctx = super::PluginDiscoveryContext {
            trust: TrustDecision::Allowed,
            ..base_ctx
        };
        let trusted_resolved = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(trusted_resolved.len(), 1);
        assert_eq!(trusted_resolved[0].name, "mcp");
        assert_eq!(
            trusted_resolved[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                project_mcp.to_string_lossy().into_owned(),
            ]
        );

        let user_ox = xdg_dir.path().join("ox");
        std::fs::create_dir_all(&user_ox).expect("create user ox dir");
        let user_mcp_json = user_ox.join("mcp.json");
        std::fs::write(&user_mcp_json, "{}").expect("write user mcp.json");

        let xdg_resolved = super::resolve_effective_plugins_with_ctx(&[], &base_ctx);
        assert_eq!(xdg_resolved.len(), 1);
        assert_eq!(
            xdg_resolved[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                user_mcp_json.to_string_lossy().into_owned(),
            ]
        );

        let trusted_precedence = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(trusted_precedence.len(), 1);
        assert_eq!(
            trusted_precedence[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                project_mcp.to_string_lossy().into_owned(),
            ]
        );

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("mcp")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
            []
        );

        let no_files_ctx = super::PluginDiscoveryContext {
            xdg_config_home: None,
            ..base_ctx
        };
        let inline_cfg = vec![PluginConfig {
            config: json!({ "servers": { "local": { "command": "echo" } } }),
            ..plugin_entry("mcp")
        }];
        let inline_resolved = super::resolve_effective_plugins_with_ctx(&inline_cfg, &no_files_ctx);
        assert_eq!(inline_resolved.len(), 1);
        assert_eq!(inline_resolved[0].command, vec![mcp_bin_str.clone()]);

        let force_enabled = vec![PluginConfig {
            enabled: Some(true),
            ..plugin_entry("mcp")
        }];
        let forced_resolved =
            super::resolve_effective_plugins_with_ctx(&force_enabled, &no_files_ctx);
        assert_eq!(forced_resolved.len(), 1);
        assert_eq!(forced_resolved[0].command, vec![mcp_bin_str]);
    }

    #[test]
    fn resolve_effective_plugins_auto_enables_tools_with_unbounded_default_timeout() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let tools_bin = write_executable(exe_dir.path(), "ox-plugin-tools");
        let tools_bin_str = tools_bin.to_string_lossy().into_owned();

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let auto = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].name, "tools");
        assert_eq!(auto[0].command, vec![tools_bin_str.clone()]);
        assert_eq!(auto[0].timeout_ms, Some(0));

        let env_only = vec![PluginConfig {
            env: BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]),
            ..plugin_entry("tools")
        }];
        let with_env = super::resolve_effective_plugins_with_ctx(&env_only, &ctx);
        assert_eq!(with_env.len(), 1);
        assert_eq!(with_env[0].timeout_ms, Some(0));
        assert_eq!(with_env[0].env.get("FOO").map(String::as_str), Some("bar"));

        let custom_timeout = vec![PluginConfig {
            timeout_ms: Some(15_000),
            ..plugin_entry("tools")
        }];
        let overridden = super::resolve_effective_plugins_with_ctx(&custom_timeout, &ctx);
        assert_eq!(overridden.len(), 1);
        assert_eq!(overridden[0].command, vec![tools_bin_str]);
        assert_eq!(overridden[0].timeout_ms, Some(15_000));

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("tools")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &ctx),
            []
        );
    }

    #[tokio::test]
    async fn build_tools_and_plugins_registers_load_skill_only_when_skills_exist() {
        let wire: Arc<dyn Wire> = Arc::new(EmptyWire);

        for has_skills in [false, true] {
            let dir = TempDir::new().expect("create temp dir");
            let skills = if has_skills {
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
                discover_skills(dir.path(), TrustDecision::Allowed)
            } else {
                Arc::new(ox_core::skills::SkillRegistry::default())
            };

            let (tools, _hooks, plugins) = build_tools_and_plugins(ToolsAndPluginsParams {
                workdir: dir.path(),
                plugins: &[],
                skills: &skills,
                wire: &wire,
                wire_model: TEST_MODEL,
                max_turns: DEFAULT_MAX_TURNS,
                hooks: Vec::new(),
                state_db_path: None,
                hint_tx: None,
            })
            .await
            .expect("build tools");

            assert!(plugins.is_empty(), "has_skills={has_skills}");
            assert!(
                tools.get("invoke_subagent").is_some(),
                "has_skills={has_skills}"
            );
            assert_eq!(
                tools.get("load_skill").is_some(),
                has_skills,
                "has_skills={has_skills}"
            );
        }
    }

    #[tokio::test]
    async fn spawn_plugins_skips_disabled_entries_even_with_empty_command() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("disabled-plugin")
        }];
        let clients = spawn_plugins(&disabled, callback, None)
            .await
            .expect("disabled plugin should be skipped");
        assert!(clients.is_empty());
    }

    #[tokio::test]
    async fn spawn_plugins_reports_plugin_name_context_on_failure() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let bad = vec![plugin_entry("broken-plugin")];
        let err = spawn_plugins(&bad, callback, None)
            .await
            .expect_err("empty command should fail");
        assert!(
            err.to_string()
                .contains("failed to start plugin `broken-plugin`")
        );
    }

    #[tokio::test]
    async fn spawn_plugins_shuts_down_started_plugins_on_partial_failure() {
        let dir = TempDir::new().expect("create temp dir");
        let shutdown_marker = dir.path().join("first-plugin-shutdown");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh");
        let callback = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));

        let plugins = vec![
            PluginConfig {
                command: vec![
                    "sh".to_owned(),
                    script.to_string_lossy().into_owned(),
                    "echo_shutdown".to_owned(),
                    shutdown_marker.to_string_lossy().into_owned(),
                ],
                timeout_ms: Some(5_000),
                ..plugin_entry("healthy-first")
            },
            plugin_entry("broken-second"),
        ];

        let err = spawn_plugins(&plugins, callback, None)
            .await
            .expect_err("second plugin failure should abort spawn_plugins");
        assert!(
            err.to_string()
                .contains("failed to start plugin `broken-second`")
        );
        assert!(
            shutdown_marker.exists(),
            "first plugin must be shut down when a later plugin fails to start"
        );
    }

    #[tokio::test]
    async fn collect_plugin_prompt_sections_returns_dynamic_fallback_and_respects_overrides() {
        let dir = TempDir::new().expect("create temp dir");
        let callback: Arc<dyn HostCallback> =
            Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));

        let dyn_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "dyn".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
            })
            .with_callback(Arc::clone(&callback))
            .on_request("prompt/sections", |_| {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "dyn_sec", "content": "Dynamic plugin section" }],
                }))
            })
            .connect()
            .await
            .expect("connect dyn plugin"),
        );

        let static_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "static".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: vec![PromptSection::new(
                    "static_sec",
                    "Manifest fallback section",
                )],
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
            })
            .with_callback(callback)
            .connect()
            .await
            .expect("connect static plugin"),
        );

        let clients = vec![dyn_client, static_client];
        let sections = collect_plugin_prompt_sections(&clients, dir.path()).await;
        shutdown_plugins(&clients).await;

        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].name, "dyn_sec");
        assert_eq!(sections[0].content, "Dynamic plugin section");
        assert_eq!(sections[1].name, "static_sec");
        assert_eq!(sections[1].content, "Manifest fallback section");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("dyn_sec.md"), "Workspace override")
            .expect("write override");

        let skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        let untrusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: None,
            workdir: dir.path().to_path_buf(),
            model: None,
            memory_cfg: MemoryConfig::default(),
            skills: Arc::clone(&skills),
            plugin_sections: sections.clone(),
            trust: TrustDecision::Untrusted,
        })
        .expect("build untrusted prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Dynamic plugin section"));
        assert!(untrusted_prompt.contains("Manifest fallback section"));
        assert!(!untrusted_prompt.contains("Workspace override"));

        let trusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: None,
            workdir: dir.path().to_path_buf(),
            model: None,
            memory_cfg: MemoryConfig::default(),
            skills,
            plugin_sections: sections,
            trust: TrustDecision::Allowed,
        })
        .expect("build trusted prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains("Workspace override"));
        assert!(!trusted_prompt.contains("Dynamic plugin section"));
        assert!(trusted_prompt.contains("Manifest fallback section"));
    }

    struct EmptyWire;

    #[async_trait]
    impl Wire for EmptyWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            Ok(Box::pin(stream::empty()))
        }
    }

    fn write_executable(dir: &Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write plugin stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod executable");
        path
    }

    fn plugin_entry(name: &str) -> PluginConfig {
        PluginConfig {
            name: name.to_owned(),
            command: Vec::new(),
            enabled: None,
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }
}
