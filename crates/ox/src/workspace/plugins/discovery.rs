//! Official plugin discovery, config merging, folding, and sandbox injection.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use ox_core::config::{ProviderConfig, SandboxConfig};
use ox_core::plugin::{PluginConfig, resolve_plugin_binary_in};
use ox_core::trust::TrustDecision;
use ox_sys::xdg;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoEnablePolicy {
    Always,
    AlwaysLayered(&'static [&'static str]),
    WhenConfigured(&'static [&'static str]),
    WhenProviderReferenced,
}

#[derive(Clone, Copy)]
struct OfficialPluginSpec {
    name: &'static str,
    binary: &'static str,
    policy: AutoEnablePolicy,
    default_timeout_ms: Option<u64>,
    default_startup_timeout_ms: Option<u64>,
}

const OFFICIAL_PLUGINS: &[OfficialPluginSpec] = &[
    OfficialPluginSpec {
        name: "catalog",
        binary: "ox-plugin-catalog",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "compaction",
        binary: "ox-plugin-compaction",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "memory",
        binary: "ox-plugin-memory",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "schedule",
        binary: "ox-plugin-schedule",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "skills",
        binary: "ox-plugin-skills",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "stats",
        binary: "ox-plugin-stats",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "tools",
        binary: "ox-plugin-tools",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "auth-openai",
        binary: "ox-plugin-auth-openai",
        policy: AutoEnablePolicy::WhenProviderReferenced,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "goal",
        binary: "ox-plugin-goal",
        policy: AutoEnablePolicy::AlwaysLayered(&["goal.toml"]),
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "guard",
        binary: "ox-plugin-guard",
        policy: AutoEnablePolicy::AlwaysLayered(&["guard.toml"]),
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "mcp",
        binary: "ox-plugin-mcp",
        policy: AutoEnablePolicy::WhenConfigured(&["mcp.toml", "mcp.json"]),
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: Some(0),
    },
];

pub(crate) fn official_plugin_project_config_files() -> impl Iterator<Item = &'static str> {
    OFFICIAL_PLUGINS
        .iter()
        .flat_map(|spec| match spec.policy {
            AutoEnablePolicy::Always | AutoEnablePolicy::WhenProviderReferenced => &[][..],
            AutoEnablePolicy::AlwaysLayered(files) | AutoEnablePolicy::WhenConfigured(files) => {
                files
            }
        })
        .copied()
}

pub(crate) struct PluginDiscoveryContext<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) trust: TrustDecision,
    pub(crate) exe_dir: Option<&'a Path>,
    pub(crate) path_env: Option<&'a OsStr>,
    pub(crate) xdg_config_home: Option<&'a Path>,
    pub(crate) referenced_auth_plugins: &'a [String],
}

pub(crate) struct ProcessPluginDiscoveryEnv {
    pub(crate) exe_dir: Option<PathBuf>,
    pub(crate) path_env: Option<OsString>,
    pub(crate) xdg_config_home: Option<PathBuf>,
}

impl ProcessPluginDiscoveryEnv {
    pub(crate) fn from_process() -> Self {
        Self {
            exe_dir: std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf)),
            path_env: std::env::var_os("PATH"),
            xdg_config_home: xdg::config_home(),
        }
    }

    pub(crate) fn context<'a>(
        &'a self,
        workdir: &'a Path,
        trust: TrustDecision,
        referenced_auth_plugins: &'a [String],
    ) -> PluginDiscoveryContext<'a> {
        PluginDiscoveryContext {
            workdir,
            trust,
            exe_dir: self.exe_dir.as_deref(),
            path_env: self.path_env.as_deref(),
            xdg_config_home: self.xdg_config_home.as_deref(),
            referenced_auth_plugins,
        }
    }
}

pub(crate) fn collect_referenced_auth_plugins(
    providers: &BTreeMap<String, ProviderConfig>,
) -> Vec<String> {
    providers
        .values()
        .filter_map(ProviderConfig::configured_auth_plugin)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn is_daemon_global_plugin(name: &str) -> bool {
    matches!(
        name,
        "catalog" | "compaction" | "memory" | "schedule" | "stats"
    ) || name.starts_with("auth-")
}

pub(crate) fn resolve_official_plugin_binary(name: &str) -> Option<PathBuf> {
    let spec = OFFICIAL_PLUGINS
        .iter()
        .find(|spec| spec.name == name || spec.binary == name)?;
    ox_core::plugin::resolve_plugin_binary(spec.binary)
}

pub(in crate::workspace) fn find_plugin_config<'a>(
    plugins: &'a [PluginConfig],
    target: &str,
    config_name_override: Option<&str>,
) -> Option<&'a PluginConfig> {
    if let Some(override_name) = config_name_override
        && let Some(found) = plugins
            .iter()
            .find(|cfg| cfg.is_enabled() && cfg.name == override_name)
    {
        return Some(found);
    }
    if let Some(found) = plugins
        .iter()
        .find(|cfg| cfg.is_enabled() && cfg.name == target)
    {
        return Some(found);
    }
    plugins.iter().find(|cfg| {
        cfg.is_enabled()
            && OFFICIAL_PLUGINS
                .iter()
                .any(|spec| spec.name == cfg.name && spec.binary == target)
    })
}

pub(crate) fn merge_inline_plugin_tables(
    plugins: &[PluginConfig],
    mcp: &toml::Table,
    guard: &toml::Table,
) -> Result<Vec<PluginConfig>> {
    let mut merged = Vec::with_capacity(plugins.len() + 2);
    for (name, table) in [("mcp", mcp), ("guard", guard)] {
        if table.is_empty() {
            continue;
        }
        merged.push(inline_plugin_table_to_config(name, table)?);
    }
    merged.extend(plugins.iter().cloned());
    Ok(merged)
}

fn inline_plugin_table_to_config(name: &str, table: &toml::Table) -> Result<PluginConfig> {
    let mut payload = table.clone();
    let enabled = match payload.remove("enabled") {
        Some(toml::Value::Boolean(flag)) => Some(flag),
        Some(other) => {
            let kind = other.type_str();
            bail!("[{name}].enabled must be a boolean, got {kind}");
        }
        None => None,
    };
    let config = if payload.is_empty() {
        Value::Null
    } else {
        serde_json::to_value(payload)
            .with_context(|| format!("failed to serialize [{name}] configuration table"))?
    };
    Ok(PluginConfig {
        name: name.to_owned(),
        command: Vec::new(),
        enabled,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config,
    })
}

pub(crate) fn resolve_effective_plugins(
    configured: &[PluginConfig],
    referenced_auth_plugins: &[String],
    workdir: &Path,
    trust: TrustDecision,
) -> Vec<PluginConfig> {
    let env = ProcessPluginDiscoveryEnv::from_process();
    let ctx = env.context(workdir, trust, referenced_auth_plugins);
    resolve_effective_plugins_with_ctx(configured, &ctx)
}

pub(crate) fn resolve_effective_plugins_with_ctx(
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
            apply_official_timeout_defaults(&mut entry, spec);
            effective.push(entry);
            continue;
        }

        let Some(discovered_configs) =
            discover_policy_configs(spec.policy, spec.name, user_entry.as_ref(), ctx)
        else {
            continue;
        };

        let Some(binary_path) = resolve_plugin_binary_in(spec.binary, ctx.exe_dir, ctx.path_env)
        else {
            if user_entry.is_some() {
                tracing::warn!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found, skipping configured override"
                );
            } else {
                tracing::debug!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found, skipping auto-enable"
                );
            }
            continue;
        };

        let mut command = vec![binary_path.to_string_lossy().into_owned()];
        for (flag, config_path) in discovered_configs {
            command.push(flag.to_owned());
            command.push(config_path.to_string_lossy().into_owned());
        }

        let resolved = match user_entry {
            Some(mut entry) => {
                entry.command = command;
                apply_official_timeout_defaults(&mut entry, spec);
                entry
            }

            None => PluginConfig {
                name: spec.name.to_owned(),
                command,
                enabled: None,
                timeout_ms: spec.default_timeout_ms,
                startup_timeout_ms: spec.default_startup_timeout_ms,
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

pub(crate) fn fold_configured_plugins(configured: &[PluginConfig]) -> Vec<PluginConfig> {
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
            if cfg.startup_timeout_ms.is_some() {
                existing.startup_timeout_ms = cfg.startup_timeout_ms;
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

fn apply_official_timeout_defaults(entry: &mut PluginConfig, spec: &OfficialPluginSpec) {
    if entry.startup_timeout_ms.is_none() && matches!(entry.timeout_ms, None | Some(0)) {
        entry.startup_timeout_ms = spec.default_startup_timeout_ms;
    }
    if entry.timeout_ms.is_none() {
        entry.timeout_ms = spec.default_timeout_ms;
    }
}

fn discover_policy_configs(
    policy: AutoEnablePolicy,
    plugin_name: &str,
    user_entry: Option<&PluginConfig>,
    ctx: &PluginDiscoveryContext<'_>,
) -> Option<Vec<(&'static str, PathBuf)>> {
    match policy {
        AutoEnablePolicy::Always => Some(Vec::new()),
        AutoEnablePolicy::AlwaysLayered(filenames) => {
            Some(discover_layered_plugin_configs(ctx, filenames))
        }
        AutoEnablePolicy::WhenConfigured(filenames) => {
            let explicitly_active = user_entry.is_some_and(|entry| {
                entry.enabled == Some(true) || is_non_empty_config(&entry.config)
            });
            let discovered = discover_plugin_config(ctx, filenames);
            (discovered.is_some() || explicitly_active).then(|| {
                discovered
                    .into_iter()
                    .map(|path| ("--config", path))
                    .collect()
            })
        }
        AutoEnablePolicy::WhenProviderReferenced => {
            let referenced = ctx
                .referenced_auth_plugins
                .iter()
                .any(|name| name == plugin_name);
            (referenced || user_entry.is_some()).then(Vec::new)
        }
    }
}

fn discover_plugin_config(ctx: &PluginDiscoveryContext<'_>, filenames: &[&str]) -> Option<PathBuf> {
    let trusted_project_dir =
        (ctx.trust == TrustDecision::Allowed).then(|| ctx.workdir.join(".ox"));
    let xdg_dir = ctx.xdg_config_home.map(|home| home.join("ox"));

    for dir in [trusted_project_dir, xdg_dir].into_iter().flatten() {
        for filename in filenames {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn discover_layered_plugin_configs(
    ctx: &PluginDiscoveryContext<'_>,
    filenames: &[&str],
) -> Vec<(&'static str, PathBuf)> {
    let xdg_dir = ctx.xdg_config_home.map(|home| home.join("ox"));
    let trusted_project_dir =
        (ctx.trust == TrustDecision::Allowed).then(|| ctx.workdir.join(".ox"));

    let mut found = Vec::new();
    for (flag, dir) in [("--config", xdg_dir), ("--overlay", trusted_project_dir)] {
        if let Some(dir) = dir
            && let Some(candidate) = filenames
                .iter()
                .map(|filename| dir.join(filename))
                .find(|path| path.is_file())
        {
            found.push((flag, candidate));
        }
    }
    found
}

fn is_non_empty_config(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

pub(in crate::workspace) fn inject_tools_sandbox_config(
    plugins: &mut [PluginConfig],
    sandbox: &SandboxConfig,
    workdir: &Path,
    ox_bin: Option<&Path>,
) -> Result<()> {
    if !sandbox.enabled {
        return Ok(());
    }
    let spec = sandbox.resolve(workdir);
    let spec_value =
        serde_json::to_value(&spec).context("failed to serialize resolved sandbox policy")?;
    let bin_value = ox_bin
        .map(|bin| serde_json::to_value(bin).context("failed to serialize ox binary path"))
        .transpose()?;
    for plugin in plugins.iter_mut() {
        if plugin.name != "tools" {
            continue;
        }
        if !plugin.config.is_object() {
            plugin.config = Value::Object(serde_json::Map::new());
        }
        if let Some(obj) = plugin.config.as_object_mut() {
            obj.insert("sandbox".to_owned(), spec_value.clone());
            if let Some(bin_val) = &bin_value {
                obj.insert("ox_bin".to_owned(), bin_val.clone());
            }
        }
    }
    Ok(())
}

pub(crate) struct SkillsConfigInjection<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) trust: TrustDecision,
    pub(crate) user_skills_dir: Option<&'a Path>,
    pub(crate) package_skill_dirs: &'a [PathBuf],
    pub(crate) include_global_roots: Option<bool>,
    pub(crate) inline_trigger: Option<&'a str>,
}

pub(crate) fn inject_skills_config(
    plugins: &mut [PluginConfig],
    inputs: &SkillsConfigInjection<'_>,
) -> Result<()> {
    let cwd_value =
        serde_json::to_value(inputs.workdir).context("failed to serialize skills cwd")?;
    let user_dir_value = inputs
        .user_skills_dir
        .map(|dir| serde_json::to_value(dir).context("failed to serialize user_skills_dir"))
        .transpose()?;
    let pkg_dirs_value = serde_json::to_value(inputs.package_skill_dirs)
        .context("failed to serialize package_skill_dirs")?;

    for plugin in plugins.iter_mut() {
        if plugin.name != "skills" {
            continue;
        }
        if !plugin.config.is_object() {
            plugin.config = Value::Object(serde_json::Map::new());
        }
        if let Some(obj) = plugin.config.as_object_mut() {
            obj.insert("cwd".to_owned(), cwd_value.clone());
            obj.insert(
                "trusted".to_owned(),
                Value::Bool(inputs.trust == TrustDecision::Allowed),
            );
            if let Some(user_dir) = &user_dir_value {
                obj.insert("user_skills_dir".to_owned(), user_dir.clone());
            }
            obj.insert("package_skill_dirs".to_owned(), pkg_dirs_value.clone());
            if let Some(include_global) = inputs.include_global_roots {
                obj.insert(
                    "include_global_roots".to_owned(),
                    Value::Bool(include_global),
                );
            }
            if let Some(trigger) = inputs.inline_trigger
                && !obj.contains_key("inline_trigger")
            {
                obj.insert(
                    "inline_trigger".to_owned(),
                    Value::String(trigger.to_owned()),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod skills_config_tests {
    use std::path::PathBuf;

    use ox_core::plugin::PluginConfig;
    use ox_core::trust::TrustDecision;
    use serde_json::json;

    use super::{SkillsConfigInjection, inject_skills_config};

    #[test]
    fn inject_skills_config_populates_fields_and_preserves_explicit_inline_trigger() {
        let mut plugins = vec![
            PluginConfig {
                name: "skills".to_owned(),
                command: vec!["ox-plugin-skills".to_owned()],
                enabled: None,
                env: std::collections::BTreeMap::new(),
                config: json!({ "inline_trigger": ":" }),
                timeout_ms: None,
                startup_timeout_ms: None,
            },
            PluginConfig {
                name: "tools".to_owned(),
                command: vec!["ox-plugin-tools".to_owned()],
                enabled: None,
                env: std::collections::BTreeMap::new(),
                config: serde_json::Value::Null,
                timeout_ms: None,
                startup_timeout_ms: None,
            },
        ];

        inject_skills_config(
            &mut plugins,
            &SkillsConfigInjection {
                workdir: &PathBuf::from("/repo"),
                trust: TrustDecision::Allowed,
                user_skills_dir: Some(&PathBuf::from("/user/skills")),
                package_skill_dirs: &[PathBuf::from("/pkg/skills")],
                include_global_roots: Some(false),
                inline_trigger: Some("$"),
            },
        )
        .expect("inject skills config");

        assert_eq!(plugins[0].config["cwd"], json!("/repo"));
        assert_eq!(plugins[0].config["trusted"], json!(true));
        assert_eq!(plugins[0].config["user_skills_dir"], json!("/user/skills"));
        assert_eq!(
            plugins[0].config["package_skill_dirs"],
            json!(["/pkg/skills"])
        );
        assert_eq!(plugins[0].config["include_global_roots"], json!(false));
        assert_eq!(plugins[0].config["inline_trigger"], json!(":"));
        assert_eq!(plugins[1].config, serde_json::Value::Null);
    }
}
