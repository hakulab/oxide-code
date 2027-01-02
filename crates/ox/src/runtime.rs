//! Configuration, provider, model catalog, and working directory resolution.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use ox_core::agent::{AgentConfig, DEFAULT_MAX_STOP_BLOCKS};
use ox_core::catalog::{CatalogError, CatalogModel, CatalogSources, ModelCatalog, ModelPricing};
use ox_core::client::{AuthPluginRegistry, ReasoningEffort, Wire};
use ox_core::config::{
    AgentProfile, AttachmentsConfig, CompactionConfig, Config, ConfigError, LoadedConfig,
    ModelConfig, ProviderConfig, ProviderWire, SandboxConfig, default_bundled_package_dirs,
    discover_profiles_in_dir, lookup_profile, merge_extra_body, merge_server_tools,
    resolve_model_role,
};
use ox_core::hooks::HookConfig;
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginConfig;
use ox_core::subagent::{ConfigModelResolver, ModelResolver, ResolvedModelTarget};
use tokio::signal::unix::{SignalKind, signal};

const CONFIG_DIR_NAME: &str = "ox";
const CONFIG_FILENAME: &str = "config.toml";
const CATALOG_DIR_NAME: &str = "catalog";
const MODELS_FILENAME: &str = "models.toml";

#[derive(Debug)]
pub(crate) struct ModelRuntime {
    pub(crate) config_key: Option<String>,
    pub(crate) provider: ProviderConfig,
    pub(crate) wire_model: String,
    pub(crate) display_name: Option<String>,
    pub(crate) pricing: Option<ModelPricing>,
    pub(crate) context_window: Option<u64>,
    pub(crate) max_output_tokens: Option<u32>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) server_tools: Vec<serde_json::Value>,
    pub(crate) extra_body: BTreeMap<String, serde_json::Value>,
    pub(crate) catalog_model: Option<CatalogModel>,
}

#[derive(Debug, Default)]
pub(crate) struct WorkspaceExtensions {
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) max_stop_blocks: Option<usize>,
    pub(crate) max_parallel_tool_calls: Option<usize>,
    pub(crate) session_mode: Option<SessionMode>,
    pub(crate) configured_plugins: Vec<PluginConfig>,
    pub(crate) referenced_auth_plugins: Vec<String>,
    pub(crate) plugins: Vec<PluginConfig>,
    pub(crate) attachments: AttachmentsConfig,
    pub(crate) compaction: CompactionConfig,
    pub(crate) sandbox: SandboxConfig,
    pub(crate) user_skills_dir: Option<PathBuf>,
    pub(crate) package_skill_dirs: Vec<PathBuf>,
    pub(crate) skill_inline_trigger: Option<String>,
    pub(crate) prompt_dirs: Vec<PathBuf>,
    pub(crate) instruction_files: Vec<PathBuf>,
}

impl WorkspaceExtensions {
    pub(crate) fn take_from(loaded: &mut LoadedConfig, path: Option<&Path>) -> Result<Self> {
        let package_skill_dirs = loaded.package_skill_dirs();
        let prompt_dirs = loaded.prompt_dirs();
        let instruction_files = loaded.instruction_files();
        let cfg = &mut loaded.config;
        let plugins =
            crate::workspace::merge_inline_plugin_tables(&cfg.plugins, &cfg.mcp, &cfg.guard)
                .with_context(|| match path {
                    Some(path) => {
                        let path = path.display();
                        format!("invalid inline plugin configuration in {path}")
                    }
                    None => "invalid inline plugin configuration in bundled packages".to_owned(),
                })?;

        let referenced_auth_plugins =
            crate::workspace::collect_referenced_auth_plugins(&cfg.providers);

        let skill_inline_trigger = extract_skill_inline_trigger(&cfg.tui).map(str::to_owned);

        Ok(Self {
            hooks: std::mem::take(&mut cfg.hooks),
            max_stop_blocks: cfg.max_stop_blocks,
            max_parallel_tool_calls: cfg.max_parallel_tool_calls,
            session_mode: cfg.session_mode,
            configured_plugins: plugins.clone(),
            referenced_auth_plugins,
            plugins,
            attachments: std::mem::take(&mut cfg.attachments),
            compaction: std::mem::take(&mut cfg.compaction),
            sandbox: std::mem::take(&mut cfg.sandbox),
            user_skills_dir: loaded.skills_dir.take(),
            package_skill_dirs,
            skill_inline_trigger,
            prompt_dirs,
            instruction_files,
        })
    }
}

pub(crate) fn extract_skill_inline_trigger(tui: &toml::Table) -> Option<&str> {
    tui.get("input")
        .and_then(|value| value.get("triggers"))
        .and_then(|value| value.get("skill"))
        .and_then(toml::Value::as_str)
}

#[derive(Debug, Default)]
pub(crate) struct RawTuiConfig {
    pub(crate) source_path: Option<PathBuf>,
    pub(crate) theme: Option<String>,
    pub(crate) preset: Option<String>,
    pub(crate) tui: toml::Table,
    pub(crate) statusline: toml::Table,
    pub(crate) keybindings: toml::Table,
}

#[derive(Debug, Default)]
pub(crate) struct SubagentRuntimeConfig {
    pub(crate) providers: BTreeMap<String, ProviderConfig>,
    pub(crate) models: BTreeMap<String, ModelConfig>,
    pub(crate) model_roles: BTreeMap<String, String>,
    pub(crate) default_model_key: Option<String>,
    pub(crate) cli_reasoning_effort: Option<ReasoningEffort>,
    pub(crate) base_profiles: BTreeMap<String, AgentProfile>,
    pub(crate) profiles: BTreeMap<String, AgentProfile>,
    pub(crate) active_provider: Option<String>,
    pub(crate) catalog: ModelCatalog,
}

impl SubagentRuntimeConfig {
    pub(crate) fn profiles_for_workdir(
        &self,
        project_root: Option<&Path>,
    ) -> BTreeMap<String, AgentProfile> {
        overlay_project_profiles(&self.base_profiles, project_root)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveProfile {
    pub(crate) name: String,
    pub(crate) profile: AgentProfile,
}

#[derive(Debug)]
pub(crate) struct ResolvedRuntime {
    pub(crate) model: ModelRuntime,
    pub(crate) active_profile: Option<ActiveProfile>,
    pub(crate) extensions: WorkspaceExtensions,
    pub(crate) tui: RawTuiConfig,
    pub(crate) acp: toml::Table,
    pub(crate) subagent: SubagentRuntimeConfig,
    pub(crate) auth_registry: AuthPluginRegistry,
}

impl ResolvedRuntime {
    pub(crate) fn active_profile(&self) -> Option<&AgentProfile> {
        self.active_profile.as_ref().map(|active| &active.profile)
    }

    #[cfg(test)]
    pub(crate) fn active_profile_name(&self) -> Option<&str> {
        self.active_profile
            .as_ref()
            .map(|active| active.name.as_str())
    }

    pub(crate) fn agent_config(
        &self,
        system: Option<String>,
        max_turns: Option<usize>,
    ) -> AgentConfig {
        let profile = self.active_profile();
        AgentConfig {
            model: self.model.wire_model.clone(),
            provider: Some(self.model.provider.wire.as_str().to_owned()),
            agent_profile: self
                .active_profile
                .as_ref()
                .map(|active| active.name.clone()),
            pricing: self.model.pricing,
            context_window: self.model.context_window,
            max_output_tokens: self.model.max_output_tokens,
            reasoning_effort: self.model.reasoning_effort,
            server_tools: self.model.server_tools.clone(),
            extra_body: self.model.extra_body.clone(),
            system: system.or_else(|| profile.and_then(|p| p.system_prompt.clone())),
            system_breakdown: None,
            pinned_context: profile.map(|p| p.skills.clone()).unwrap_or_default(),
            preloaded_context_tags: Vec::new(),
            max_turns: max_turns.or_else(|| profile.and_then(|p| p.max_turns)),
            max_stop_blocks: self
                .extensions
                .max_stop_blocks
                .unwrap_or(DEFAULT_MAX_STOP_BLOCKS),
            max_parallel_tool_calls: self.extensions.max_parallel_tool_calls,
            compaction: self.extensions.compaction.clone(),
            session_mode: SessionMode::default(),
        }
    }

    pub(crate) fn build_model_resolver(
        &self,
        parent_wire: Arc<dyn Wire>,
        default_reasoning_effort: Option<ReasoningEffort>,
    ) -> Arc<dyn ModelResolver> {
        self.build_config_model_resolver(parent_wire, default_reasoning_effort)
    }

    pub(crate) fn build_model_resolver_for_agent(
        &self,
        agent: &ox_core::agent::Agent,
        startup_wire: &Arc<dyn Wire>,
        active_profile: Option<&AgentProfile>,
    ) -> Arc<dyn ModelResolver> {
        let live_wire = Arc::clone(agent.wire());
        let active_provider = Arc::ptr_eq(&live_wire, startup_wire)
            .then(|| self.subagent.active_provider.clone())
            .flatten();
        let cfg = agent.config();
        let catalog_model = agent
            .attachment_resolver()
            .map(|resolver| resolver.model().clone())
            .or_else(|| self.subagent.catalog.get(&cfg.model).cloned());
        let display_name = catalog_model
            .as_ref()
            .map(|entry| entry.display_name().to_owned());
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&live_wire),
            model: cfg.model.clone(),
            provider: cfg.provider.clone(),
            pricing: cfg.pricing,
            display_name,
            context_window: cfg.context_window,
            max_output_tokens: cfg.max_output_tokens,
            reasoning_effort: cfg.reasoning_effort,
            server_tools: cfg.server_tools.clone(),
            extra_body: cfg.extra_body.clone(),
            catalog_model,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        };
        Arc::new(
            ConfigModelResolver::new(
                live_wire,
                active_provider,
                default_target,
                self.subagent.providers.clone(),
                self.subagent.models.clone(),
                self.subagent.profiles.clone(),
                self.subagent.catalog.clone(),
            )
            .with_model_roles(self.subagent.model_roles.clone())
            .with_active_profile_model_roles(
                active_profile
                    .map(|p| p.model_roles.clone())
                    .unwrap_or_default(),
            )
            .with_base_model_fallback(
                self.subagent.default_model_key.clone(),
                self.subagent.cli_reasoning_effort,
            )
            .with_auth_registry(self.auth_registry.clone()),
        )
    }

    pub(crate) fn build_config_model_resolver(
        &self,
        parent_wire: Arc<dyn Wire>,
        default_reasoning_effort: Option<ReasoningEffort>,
    ) -> Arc<ConfigModelResolver> {
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&parent_wire),
            model: self.model.wire_model.clone(),
            provider: Some(self.model.provider.wire.as_str().to_owned()),
            pricing: self.model.pricing,
            display_name: self.model.display_name.clone(),
            context_window: self.model.context_window,
            max_output_tokens: self.model.max_output_tokens,
            reasoning_effort: default_reasoning_effort,
            server_tools: self.model.server_tools.clone(),
            extra_body: self.model.extra_body.clone(),
            catalog_model: self.model.catalog_model.clone(),
            resolution: ox_core::subagent::ModelResolution::Inherited,
        };
        self.build_config_model_resolver_with_profiles(
            parent_wire,
            default_target,
            self.subagent.profiles.clone(),
            self.subagent.catalog.clone(),
        )
    }

    pub(crate) fn build_config_model_resolver_with_profiles(
        &self,
        parent_wire: Arc<dyn Wire>,
        default_target: ResolvedModelTarget,
        profiles: BTreeMap<String, AgentProfile>,
        catalog: ModelCatalog,
    ) -> Arc<ConfigModelResolver> {
        Arc::new(
            ConfigModelResolver::new(
                parent_wire,
                self.subagent.active_provider.clone(),
                default_target,
                self.subagent.providers.clone(),
                self.subagent.models.clone(),
                profiles,
                catalog,
            )
            .with_model_roles(self.subagent.model_roles.clone())
            .with_active_profile_model_roles(
                self.active_profile()
                    .map(|p| p.model_roles.clone())
                    .unwrap_or_default(),
            )
            .with_base_model_fallback(
                self.subagent.default_model_key.clone(),
                self.subagent.cli_reasoning_effort,
            )
            .with_default_model_key(self.model.config_key.clone())
            .with_auth_registry(self.auth_registry.clone()),
        )
    }
}

#[derive(Default)]
pub(crate) struct ProviderLookup<'a> {
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) default_config_path: Option<PathBuf>,
    pub(crate) bundled_package_dirs: Option<Vec<PathBuf>>,
    pub(crate) project_root: Option<&'a Path>,
    pub(crate) model_arg: Option<&'a str>,
    pub(crate) profile_arg: Option<&'a str>,
    pub(crate) no_profile: bool,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) reasoning_effort_arg: Option<ReasoningEffort>,
}

pub(crate) fn resolve_workdir(cwd: Option<PathBuf>) -> Result<PathBuf> {
    let raw = match cwd {
        Some(dir) if dir.is_absolute() => dir,
        Some(dir) => std::env::current_dir()
            .context("failed to determine current directory")?
            .join(dir),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    if !raw.is_dir() {
        bail!(
            "working directory does not exist or is not a directory: {}",
            raw.display()
        );
    }
    Ok(ox_sys::fs::normalize_lexical_path(&raw))
}

pub(crate) fn load_session_model_catalog(
    project_root: Option<&Path>,
    models: &BTreeMap<String, ModelConfig>,
) -> Result<ModelCatalog> {
    let user_path =
        ox_sys::xdg::config_home().map(|dir| dir.join(CONFIG_DIR_NAME).join(MODELS_FILENAME));
    let (catalog, sources) = load_model_catalog(user_path.as_deref(), project_root)?;
    catalog
        .validate_model_configs(models)
        .map_err(|err| anyhow!(format_catalog_error(&err, &sources)))?;
    Ok(catalog)
}

pub(crate) fn resolve_default_config_path() -> Option<PathBuf> {
    ox_sys::xdg::config_home().map(|dir| dir.join(CONFIG_DIR_NAME).join(CONFIG_FILENAME))
}

pub(crate) async fn resolve_provider(mut lookup: ProviderLookup<'_>) -> Result<ResolvedRuntime> {
    let user_catalog_path = user_catalog_path_from_config(lookup.default_config_path.as_deref());
    let (catalog, sources) = load_model_catalog(user_catalog_path.as_deref(), lookup.project_root)?;
    let bundled_dirs = lookup
        .bundled_package_dirs
        .take()
        .unwrap_or_else(default_bundled_package_dirs);

    let (mut fallback_loaded, path) = load_workspace_config(
        lookup.config_path.take(),
        lookup.default_config_path.take(),
        bundled_dirs,
    )
    .await?;
    if let Some(path) = path {
        return resolve_runtime_from_config(fallback_loaded, &path, lookup, catalog, &sources);
    }

    let tui = resolve_tui_from_loaded(&mut fallback_loaded, None);
    let extensions = WorkspaceExtensions::take_from(&mut fallback_loaded, None)?;
    let cfg = fallback_loaded.config;
    let base_profiles = cfg.profiles;
    let profiles = overlay_project_profiles(&base_profiles, lookup.project_root);
    let active_profile = resolve_active_profile(
        lookup.no_profile,
        lookup.profile_arg,
        cfg.default_profile.as_deref(),
        &profiles,
    )?;
    let raw_model = lookup
        .model_arg
        .or_else(|| {
            active_profile
                .as_ref()
                .and_then(|active| active.profile.model.as_deref())
        })
        .context("pass --model <id> (defaults to the google wire without config), --config <path>, or configure ~/.config/ox/config.toml with default_model")?;
    let empty_roles = BTreeMap::new();
    let profile_roles = active_profile
        .as_ref()
        .map_or(&empty_roles, |active| &active.profile.model_roles);
    let model = resolve_model_role(raw_model, &[profile_roles, &cfg.model_roles])?.to_owned();
    let requested_effort = lookup.reasoning_effort_arg.or_else(|| {
        active_profile
            .as_ref()
            .and_then(|active| active.profile.reasoning_effort)
    });
    let metadata = catalog.resolve_metadata_for_id(&model, requested_effort);

    Ok(ResolvedRuntime {
        model: ModelRuntime {
            config_key: None,
            provider: ProviderConfig {
                wire: ProviderWire::Google,
                base_url: lookup.base_url,
                api_key: lookup.api_key,
                api_key_file: None,
                auth_plugin: None,
                auth_account: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                wire_hints: ox_core::config::ProviderWireHints::default(),
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                proxy_url: None,
                proxy_url_file: None,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
            wire_model: model,
            display_name: metadata.display_name,
            pricing: metadata.pricing,
            context_window: metadata.context_window,
            max_output_tokens: metadata.max_output_tokens,
            reasoning_effort: metadata.reasoning_effort,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: metadata.catalog_model,
        },
        active_profile,
        extensions,
        tui,
        acp: cfg.acp,
        subagent: SubagentRuntimeConfig {
            model_roles: cfg.model_roles,
            cli_reasoning_effort: lookup.reasoning_effort_arg,
            base_profiles,
            profiles,
            catalog,
            ..SubagentRuntimeConfig::default()
        },
        auth_registry: AuthPluginRegistry::new(),
    })
}

pub(crate) async fn load_workspace_config(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    bundled_dirs: Vec<PathBuf>,
) -> Result<(LoadedConfig, Option<PathBuf>)> {
    let Some(source) = resolve_config_source(config_path, default_config_path) else {
        let loaded = tokio::task::spawn_blocking(move || Config::load_bundled_only(&bundled_dirs))
            .await
            .context("bundled package loader task panicked")?
            .context("failed to load bundled resource packages")?;
        return Ok((loaded, None));
    };

    let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
    let path = source.path().to_path_buf();
    let loaded = tokio::task::spawn_blocking(move || source.load_with_bundled(&bundled_dirs))
        .await
        .context("config loader task panicked")?
        .with_context(|| {
            let path = path.display();
            format!("failed to read config {path}")
        })?;
    let path = (!is_empty_dir_fallback(is_dir_fallback, &loaded)).then_some(path);
    Ok((loaded, path))
}

fn resolve_runtime_from_config(
    mut loaded: LoadedConfig,
    path: &Path,
    lookup: ProviderLookup<'_>,
    catalog: ModelCatalog,
    catalog_sources: &CatalogSources,
) -> Result<ResolvedRuntime> {
    let tui = resolve_tui_from_loaded(&mut loaded, Some(path));
    let extensions = WorkspaceExtensions::take_from(&mut loaded, Some(path))?;
    let cfg = loaded.config;

    catalog
        .validate_model_configs(&cfg.models)
        .map_err(|err| anyhow!(format_catalog_error(&err, catalog_sources)))
        .with_context(|| format!("failed to validate model overrides from {}", path.display()))?;

    let base_profiles = cfg.profiles;
    let profiles = overlay_project_profiles(&base_profiles, lookup.project_root);
    let active_profile = resolve_active_profile(
        lookup.no_profile,
        lookup.profile_arg,
        cfg.default_profile.as_deref(),
        &profiles,
    )?;

    let raw_model_key = select_model_key(
        cfg.default_model.as_deref(),
        path,
        lookup.model_arg,
        active_profile
            .as_ref()
            .and_then(|active| active.profile.model.as_deref()),
    )?;
    let empty_roles = BTreeMap::new();
    let profile_roles = active_profile
        .as_ref()
        .map_or(&empty_roles, |active| &active.profile.model_roles);
    let model_key = resolve_model_role(raw_model_key, &[profile_roles, &cfg.model_roles])?;
    let Some(model_cfg) = cfg.models.get(model_key) else {
        if cfg.models.is_empty() {
            bail!(
                "model `{model_key}` not found in {} (no models configured)",
                path.display()
            );
        }
        let available: Vec<&str> = cfg.models.keys().map(String::as_str).collect();
        bail!(
            "model `{model_key}` not found in {} (available models: {})",
            path.display(),
            available.join(", ")
        );
    };
    let active_provider = model_cfg.provider.clone();
    let mut provider_cfg = cfg
        .providers
        .get(&active_provider)
        .with_context(|| {
            format!(
                "provider `{active_provider}` not found in {}",
                path.display()
            )
        })?
        .clone();
    apply_provider_overrides(&mut provider_cfg, lookup.base_url, lookup.api_key);

    let requested_effort = lookup.reasoning_effort_arg.or_else(|| {
        active_profile
            .as_ref()
            .and_then(|active| active.profile.reasoning_effort)
    });
    let metadata = catalog.resolve_metadata_for_config(model_cfg, requested_effort);
    let wire_model = model_cfg.model.clone();
    let server_tools = merge_server_tools(&provider_cfg.server_tools, &model_cfg.server_tools);
    let extra_body = merge_extra_body(&provider_cfg.extra_body, &model_cfg.extra_body);

    Ok(ResolvedRuntime {
        model: ModelRuntime {
            config_key: Some(model_key.to_owned()),
            provider: provider_cfg,
            wire_model,
            display_name: metadata.display_name,
            pricing: metadata.pricing,
            context_window: metadata.context_window,
            max_output_tokens: metadata.max_output_tokens,
            reasoning_effort: metadata.reasoning_effort,
            server_tools,
            extra_body,
            catalog_model: metadata.catalog_model,
        },
        active_profile,
        extensions,
        tui,
        acp: cfg.acp,
        subagent: SubagentRuntimeConfig {
            providers: cfg.providers,
            models: cfg.models,
            model_roles: cfg.model_roles,
            default_model_key: cfg.default_model,
            cli_reasoning_effort: lookup.reasoning_effort_arg,
            base_profiles,
            profiles,
            active_provider: Some(active_provider),
            catalog,
        },
        auth_registry: AuthPluginRegistry::new(),
    })
}

pub(crate) fn resolve_tui_from_loaded(
    loaded: &mut LoadedConfig,
    path: Option<&Path>,
) -> RawTuiConfig {
    let theme = loaded.config.theme.as_deref().map(|theme| {
        loaded
            .resolve_theme(theme)
            .map_or_else(|| theme.to_owned(), |p| p.display().to_string())
    });
    let mut tui = std::mem::take(&mut loaded.config.tui);
    let preset = if matches!(tui.get("preset"), Some(toml::Value::String(_))) {
        let Some(toml::Value::String(preset)) = tui.remove("preset") else {
            unreachable!();
        };
        let trimmed = preset.trim();
        (!trimmed.is_empty()).then(|| {
            loaded
                .resolve_tui_preset(trimmed)
                .map_or_else(|| trimmed.to_owned(), |p| p.display().to_string())
        })
    } else {
        None
    };

    RawTuiConfig {
        source_path: path.map(Path::to_path_buf),
        theme,
        preset,
        tui,
        statusline: std::mem::take(&mut loaded.config.statusline),
        keybindings: std::mem::take(&mut loaded.config.keybindings),
    }
}

fn overlay_project_profiles(
    base: &BTreeMap<String, AgentProfile>,
    project_root: Option<&Path>,
) -> BTreeMap<String, AgentProfile> {
    let mut merged = base.clone();
    if let Some(root) = project_root {
        merged.extend(discover_profiles_in_dir(&root.join(".ox").join("profiles")));
    }
    merged
}

fn resolve_active_profile(
    no_profile: bool,
    profile_arg: Option<&str>,
    default_profile: Option<&str>,
    profiles: &BTreeMap<String, AgentProfile>,
) -> Result<Option<ActiveProfile>> {
    if no_profile {
        return Ok(None);
    }
    let (raw_name, source_label) = match profile_arg {
        Some(raw) if raw.trim().is_empty() => bail!("--profile must not be empty"),
        Some(raw) => (raw, "profile"),
        None => match default_profile.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => (raw, "default_profile"),
            None => return Ok(None),
        },
    };
    let (name, found) =
        lookup_profile(profiles, raw_name, source_label).map_err(|msg| anyhow!(msg))?;
    Ok(Some(ActiveProfile {
        name: name.to_owned(),
        profile: found.clone(),
    }))
}

fn select_model_key<'a>(
    default_model: Option<&'a str>,
    path: &Path,
    model_arg: Option<&'a str>,
    profile_model: Option<&'a str>,
) -> Result<&'a str> {
    if let Some(name) = model_arg {
        return Ok(name);
    }
    if let Some(name) = profile_model {
        return Ok(name);
    }
    default_model.with_context(|| {
        format!(
            "no --model specified and no default_model set in {}",
            path.display()
        )
    })
}

fn apply_provider_overrides(
    provider_cfg: &mut ProviderConfig,
    base_url: Option<String>,
    api_key: Option<String>,
) {
    if let Some(url) = base_url {
        provider_cfg.base_url = Some(url);
    }
    let has_config_credentials = provider_cfg
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
        || provider_cfg.api_key_file.is_some()
        || provider_cfg.configured_auth_plugin().is_some()
        || provider_cfg.auth_command.is_some();
    if !has_config_credentials && let Some(key) = api_key {
        provider_cfg.api_key = Some(key);
    }
}

pub(crate) fn is_empty_dir_fallback(is_dir_fallback: bool, loaded: &LoadedConfig) -> bool {
    is_dir_fallback && !loaded.has_user_config
}

pub(crate) enum ConfigSource {
    File(PathBuf),
    Dir(PathBuf),
}

impl ConfigSource {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Dir(path) => path,
        }
    }

    pub(crate) fn load(&self) -> Result<LoadedConfig, ConfigError> {
        let bundled = default_bundled_package_dirs();
        self.load_with_bundled(&bundled)
    }

    pub(crate) fn load_with_bundled(
        &self,
        bundled_packages: &[PathBuf],
    ) -> Result<LoadedConfig, ConfigError> {
        match self {
            Self::File(file) => Config::load_from_file_with_bundled(file, bundled_packages),
            Self::Dir(dir) => Config::load_from_dir_with_bundled(dir, bundled_packages),
        }
    }
}

pub(crate) fn resolve_config_source(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> Option<ConfigSource> {
    match config_path {
        Some(path) => Some(ConfigSource::File(path)),

        None => match default_config_path {
            Some(path) if std::fs::symlink_metadata(&path).is_ok() => {
                Some(ConfigSource::File(path))
            }

            Some(path) => path
                .parent()
                .filter(|dir| dir.is_dir())
                .map(|dir| ConfigSource::Dir(dir.to_path_buf())),

            None => None,
        },
    }
}

pub(crate) fn cache_catalog_path() -> Option<PathBuf> {
    ox_sys::xdg::cache_home().map(|dir| {
        dir.join(CONFIG_DIR_NAME)
            .join(CATALOG_DIR_NAME)
            .join(MODELS_FILENAME)
    })
}

pub(crate) fn catalog_sources(
    user_catalog_path: Option<&Path>,
    project_root: Option<&Path>,
) -> CatalogSources {
    CatalogSources {
        cache_path: cache_catalog_path(),
        user_path: user_catalog_path.map(Path::to_path_buf),
        project_path: project_catalog_path(project_root),
    }
}

pub(crate) fn format_catalog_error(err: &CatalogError, sources: &CatalogSources) -> String {
    let mut message = err.to_string();
    if matches!(
        err,
        CatalogError::UnknownBaseModel { .. } | CatalogError::IncompleteModel { .. }
    ) && sources.cache_path.as_deref().is_some_and(|p| !p.is_file())
    {
        message.push_str(
            ". Synced model catalog cache not found. Run `ox models sync` to populate it",
        );
    }
    message
}

pub(crate) fn load_model_catalog(
    user_catalog_path: Option<&Path>,
    project_root: Option<&Path>,
) -> Result<(ModelCatalog, CatalogSources)> {
    let sources = catalog_sources(user_catalog_path, project_root);
    let catalog = ModelCatalog::load_layers(&sources)
        .map_err(|err| anyhow!(format_catalog_error(&err, &sources)))?;
    Ok((catalog, sources))
}

pub(crate) fn user_catalog_path_from_config(config_path: Option<&Path>) -> Option<PathBuf> {
    config_path
        .and_then(Path::parent)
        .map(|dir| dir.join(MODELS_FILENAME))
}

pub(crate) fn project_catalog_path(project_root: Option<&Path>) -> Option<PathBuf> {
    project_root.map(|root| root.join(".ox").join(MODELS_FILENAME))
}

pub(crate) async fn wait_for_shutdown_signal() {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::select! {
        _ = ctrl_c => {}
        () = async {
            match sigterm.as_mut() {
                Some(stream) => {
                    _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use indoc::{formatdoc, indoc};
    use ox_core::catalog::{CatalogError, CatalogSources, ModelCatalog};
    use ox_core::client::ReasoningEffort::{self, High, Low, Medium, Xhigh};
    use ox_core::client::build_wire;
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
    use tempfile::{NamedTempFile, TempDir};

    use super::{
        ProviderLookup, ResolvedRuntime, apply_provider_overrides, format_catalog_error,
        resolve_provider, resolve_workdir,
    };

    #[test]
    fn resolve_workdir_validates_directory_and_normalizes_relative_paths() {
        let dir = resolve_workdir(None).expect("default cwd should resolve");
        assert!(dir.is_dir());
        assert!(dir.is_absolute());

        let dot = resolve_workdir(Some(PathBuf::from("."))).expect("`.` should resolve");
        assert!(dot.is_absolute());
        assert_eq!(dot, dir);

        let self_via_parent =
            PathBuf::from("..").join(dir.file_name().expect("cwd has directory name"));
        let normalized = resolve_workdir(Some(self_via_parent)).expect("`../<cwd>` should resolve");
        assert!(normalized.is_absolute());
        assert_eq!(normalized, dir);

        let err = resolve_workdir(Some(PathBuf::from("/nonexistent/ox-workdir")))
            .expect_err("nonexistent directory must fail");
        assert!(err.to_string().contains("does not exist"));
    }

    #[tokio::test]
    async fn resolve_provider_loads_config_and_applies_overrides() {
        let google_model = builtin_model_id(ProviderWire::Google);
        let anthropic_model = builtin_model_id(ProviderWire::Anthropic);
        let toml = formatdoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "from-config"

            [providers.google]
            wire = "google"
            base_url = "https://default.invalid"

            [models.claude]
            provider = "anthropic"
            model = "{anthropic_model}"

            [models.fast]
            provider = "google"
            model = "{google_model}"
            max_output_tokens = 2048

            [[hooks]]
            event = "PreToolUse"
            matchers = ["bash"]
            command = ["true"]

            [[plugins]]
            name = "demo"
            command = ["true"]
        "#};

        let runtime = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                base_url: Some("https://override.invalid".into()),
                api_key: Some("cli-key".into()),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve default model");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.model.provider.base_url.as_deref(),
            Some("https://override.invalid")
        );
        assert_eq!(runtime.model.provider.api_key.as_deref(), Some("cli-key"));
        assert_eq!(runtime.model.wire_model, google_model);
        assert_eq!(runtime.model.max_output_tokens, Some(2048));
        assert!(runtime.model.context_window.is_some());
        assert_eq!(runtime.model.reasoning_effort, None);
        assert_eq!(runtime.tui.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(runtime.extensions.hooks.len(), 1);
        assert_eq!(runtime.extensions.plugins.len(), 1);

        let runtime = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                model_arg: Some("claude"),
                api_key: Some("cli-key".into()),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve explicit model");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Anthropic);
        assert_eq!(
            runtime.model.provider.api_key.as_deref(),
            Some("from-config")
        );
        assert_eq!(runtime.model.wire_model, anthropic_model);
        assert!(runtime.model.max_output_tokens.is_some());
        assert!(runtime.model.context_window.is_some());
        assert_eq!(runtime.model.reasoning_effort, None);
    }

    #[tokio::test]
    async fn resolve_provider_without_config_uses_google_and_requires_model() {
        let google_model = builtin_model_id(ProviderWire::Google);
        let runtime = resolve_provider(ProviderLookup {
            model_arg: Some(&google_model),
            base_url: Some("https://example.invalid".into()),
            api_key: Some("key".into()),
            ..isolated_lookup()
        })
        .await
        .expect("resolve without config");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.model.provider.base_url.as_deref(),
            Some("https://example.invalid")
        );
        assert_eq!(runtime.model.provider.api_key.as_deref(), Some("key"));
        assert_eq!(runtime.model.wire_model, google_model);
        assert!(runtime.model.max_output_tokens.is_some());
        assert!(runtime.model.context_window.is_some());
        assert_eq!(runtime.model.reasoning_effort, None);
        assert_eq!(runtime.extensions.hooks, []);
        assert_eq!(runtime.extensions.plugins, []);
        assert_eq!(runtime.tui.theme, None);

        let err = resolve_provider(isolated_lookup())
            .await
            .expect_err("missing model without config must fail");
        let msg = err.to_string();
        assert!(msg.contains("pass --model"), "{msg}");
        assert!(msg.contains("google wire"), "{msg}");
    }

    #[tokio::test]
    async fn resolve_provider_discovers_default_or_falls_back() {
        let default_file = NamedTempFile::new().expect("create default config");
        let default_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "default-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};
        tokio::fs::write(default_file.path(), default_toml)
            .await
            .expect("write default config");

        let explicit_file = NamedTempFile::new().expect("create explicit config");
        let explicit_toml = formatdoc! {r#"
            default_model = "smart"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "explicit-key"

            [models.smart]
            provider = "anthropic"
            model = "{TEST_MODEL_ALT}"
        "#};
        tokio::fs::write(explicit_file.path(), explicit_toml)
            .await
            .expect("write explicit config");

        let runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(default_file.path().to_path_buf()),
            ..isolated_lookup()
        })
        .await
        .expect("auto-discover default config");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Google);
        assert_eq!(
            runtime.model.provider.api_key.as_deref(),
            Some("default-key")
        );
        assert_eq!(runtime.model.wire_model, TEST_MODEL);

        let runtime = resolve_provider(ProviderLookup {
            config_path: Some(explicit_file.path().to_path_buf()),
            default_config_path: Some(default_file.path().to_path_buf()),
            ..isolated_lookup()
        })
        .await
        .expect("explicit config overrides default");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Anthropic);
        assert_eq!(
            runtime.model.provider.api_key.as_deref(),
            Some("explicit-key")
        );
        assert_eq!(runtime.model.wire_model, TEST_MODEL_ALT);

        let err = resolve_provider(ProviderLookup {
            config_path: Some(PathBuf::from("/nonexistent/explicit-ox.toml")),
            default_config_path: Some(default_file.path().to_path_buf()),
            ..isolated_lookup()
        })
        .await
        .expect_err("missing explicit config must fail");
        assert!(err.to_string().contains("failed to read config"));

        let runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(PathBuf::from("/nonexistent/default-ox.toml")),
            model_arg: Some(TEST_MODEL),
            api_key: Some("cli-key".into()),
            ..isolated_lookup()
        })
        .await
        .expect("missing default config falls back to built-in defaults");
        assert_eq!(runtime.model.provider.wire, ProviderWire::Google);
        assert_eq!(runtime.model.provider.api_key.as_deref(), Some("cli-key"));
        assert_eq!(runtime.model.wire_model, TEST_MODEL);
    }

    #[tokio::test]
    async fn resolve_provider_discovers_tui_preset_stem_from_config_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("tui")).expect("mkdir tui");
        std::fs::write(
            root.join("config.toml"),
            formatdoc! {r#"
                default_model = "m"

                [providers.p]
                wire = "openai"
                api_key = "k"

                [models.m]
                provider = "p"
                model = "{TEST_MODEL}"

                [tui]
                preset = "custom"
            "#},
        )
        .expect("write config.toml");
        std::fs::write(
            root.join("tui/custom.toml"),
            indoc! {r#"
                [glyphs]
                tool_ok = "DONE"
            "#},
        )
        .expect("write tui/custom.toml");

        let runtime = resolve_provider(ProviderLookup {
            config_path: Some(root.join("config.toml")),
            ..isolated_lookup()
        })
        .await
        .expect("resolve runtime with discovered tui preset");
        assert_eq!(
            runtime.tui.preset.as_deref(),
            Some(root.join("tui/custom.toml").to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn resolve_provider_clamps_reasoning_effort_across_user_and_project_catalogs() {
        let user_dir = TempDir::new().expect("user tempdir");
        let project_dir = TempDir::new().expect("project tempdir");
        let project_ox = project_dir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");

        std::fs::write(
            user_dir.path().join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "user-bounded-model"
                provider_wire = "openai"
                context_window = 128000
                max_output_tokens = 8192
                supports_reasoning = true
                supported_efforts = ["low", "medium"]

                [[models]]
                id = "shared-bounded-model"
                provider_wire = "openai"
                context_window = 128000
                max_output_tokens = 8192
                supports_reasoning = true
                supported_efforts = ["low"]
            "#},
        )
        .expect("write user models.toml");

        std::fs::write(
            project_ox.join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "project-plain-model"
                provider_wire = "openai"
                context_window = 32768
                max_output_tokens = 4096
                supports_reasoning = false

                [[models]]
                id = "shared-bounded-model"
                provider_wire = "openai"
                context_window = 128000
                max_output_tokens = 8192
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]
            "#},
        )
        .expect("write project models.toml");

        let default_cfg_path = user_dir.path().join("config.toml");

        assert_clamped_efforts(
            &default_cfg_path,
            project_dir.path(),
            &[
                (Some("project-plain-model"), None, None),
                (Some("project-plain-model"), Some(High), None),
                (Some("user-bounded-model"), Some(Xhigh), Some(Medium)),
                (Some("shared-bounded-model"), Some(Xhigh), Some(High)),
                (Some("shared-bounded-model"), Some(Medium), Some(Medium)),
            ],
        )
        .await;

        std::fs::write(
            &default_cfg_path,
            indoc! {r#"
                default_model = "user-model"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"

                [models.user-model]
                provider = "openai"
                model = "user-bounded-model"
                reasoning_effort = "xhigh"

                [models.shared-model]
                provider = "openai"
                model = "shared-bounded-model"
                reasoning_effort = "xhigh"
            "#},
        )
        .expect("write user config.toml");

        assert_clamped_efforts(
            &default_cfg_path,
            project_dir.path(),
            &[
                (None, None, Some(Medium)),
                (Some("shared-model"), None, Some(High)),
                (Some("user-model"), Some(Low), Some(Low)),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn resolve_provider_loads_dir_only_config_root() {
        let dir_only = tempfile::tempdir().expect("create dir-only config root");
        let root = dir_only.path();
        tokio::fs::create_dir_all(root.join("config.d"))
            .await
            .expect("create config.d");
        tokio::fs::create_dir_all(root.join("providers"))
            .await
            .expect("create providers");
        tokio::fs::create_dir_all(root.join("models"))
            .await
            .expect("create models");
        tokio::fs::write(
            root.join("config.d/01-main.toml"),
            r#"default_model = "dir""#,
        )
        .await
        .expect("write config.d/01-main.toml");
        tokio::fs::write(
            root.join("providers/openai.toml"),
            indoc! {r#"
                wire = "openai"
                api_key = "dir-key"
            "#},
        )
        .await
        .expect("write providers/openai.toml");
        tokio::fs::write(
            root.join("models/dir.toml"),
            formatdoc! {r#"
                provider = "openai"
                model = "{TEST_MODEL}"
            "#},
        )
        .await
        .expect("write models/dir.toml");

        let runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(root.join("config.toml")),
            ..isolated_lookup()
        })
        .await
        .expect("load directory-only default config root");
        assert_eq!(runtime.model.provider.wire, ProviderWire::OpenAi);
        assert_eq!(runtime.model.provider.api_key.as_deref(), Some("dir-key"));
        assert_eq!(runtime.model.wire_model, TEST_MODEL);
    }

    #[tokio::test]
    async fn resolve_provider_populates_resource_extensions_from_config_and_fallback() {
        let dir = TempDir::new().expect("tempdir");
        let pkg_a = dir.path().join("pkg-a");
        let pkg_b = dir.path().join("pkg-b");
        let user_root = dir.path().join("user");

        std::fs::create_dir_all(pkg_a.join("skills")).expect("pkg_a skills");
        std::fs::create_dir_all(pkg_a.join("prompts")).expect("pkg_a prompts");
        std::fs::write(pkg_a.join("AGENTS.md"), "pkg-a").expect("pkg_a AGENTS.md");

        std::fs::create_dir_all(pkg_b.join("skills")).expect("pkg_b skills");
        std::fs::create_dir_all(user_root.join("skills")).expect("user skills");
        std::fs::create_dir_all(user_root.join("prompts")).expect("user prompts");
        std::fs::write(user_root.join("AGENTS.md"), "user").expect("user AGENTS.md");

        let first_pkg = pkg_a.display();
        let second_pkg = pkg_b.display();
        std::fs::write(
            user_root.join("config.toml"),
            formatdoc! {r#"
                default_model = "fast"
                package_roots = ["{first_pkg}", "{second_pkg}"]

                [providers.google]
                wire = "google"
                api_key = "test-key"

                [models.fast]
                provider = "google"
                model = "{TEST_MODEL}"
            "#},
        )
        .expect("write config.toml");

        let runtime = resolve_provider(ProviderLookup {
            config_path: Some(user_root.join("config.toml")),
            bundled_package_dirs: Some(Vec::new()),
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve runtime with package roots");
        assert_eq!(
            runtime.extensions.user_skills_dir,
            Some(user_root.join("skills"))
        );
        assert_eq!(
            runtime.extensions.package_skill_dirs,
            vec![pkg_a.join("skills"), pkg_b.join("skills")]
        );
        assert_eq!(
            runtime.extensions.prompt_dirs,
            vec![pkg_a.join("prompts"), user_root.join("prompts")]
        );
        assert_eq!(
            runtime.extensions.instruction_files,
            vec![pkg_a.join("AGENTS.md"), user_root.join("AGENTS.md")]
        );

        let fallback_root = dir.path().join("fallback-user");
        std::fs::create_dir_all(fallback_root.join("prompts")).expect("fallback prompts");
        std::fs::write(fallback_root.join("AGENTS.md"), "fallback").expect("fallback AGENTS.md");

        let fallback_runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(fallback_root.join("config.toml")),
            bundled_package_dirs: Some(Vec::new()),
            model_arg: Some(TEST_MODEL),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
        .await
        .expect("no-config fallback should still discover default prompts and AGENTS.md");
        assert_eq!(fallback_runtime.extensions.user_skills_dir, None);
        assert_eq!(
            fallback_runtime.extensions.package_skill_dirs,
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            fallback_runtime.extensions.prompt_dirs,
            vec![fallback_root.join("prompts")]
        );
        assert_eq!(
            fallback_runtime.extensions.instruction_files,
            vec![fallback_root.join("AGENTS.md")]
        );
    }

    #[tokio::test]
    async fn resolve_provider_loads_bundled_packages_in_zero_config_and_layered_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundled_pkg = dir.path().join("bundled-default");
        std::fs::create_dir_all(bundled_pkg.join("skills/feedback")).expect("bundled skill dir");
        std::fs::create_dir_all(bundled_pkg.join("prompts")).expect("bundled prompts dir");
        std::fs::write(bundled_pkg.join("package.toml"), r#"name = "default""#)
            .expect("write package.toml");
        std::fs::write(
            bundled_pkg.join("skills/feedback/SKILL.md"),
            indoc! {"
                ---
                name: feedback
                description: Bundled feedback skill
                ---
                File feedback.
            "},
        )
        .expect("write SKILL.md");
        std::fs::write(bundled_pkg.join("AGENTS.md"), "bundled agents")
            .expect("write bundled AGENTS.md");

        // Zero-config with no config directory at all.
        let no_cfg_runtime = resolve_provider(ProviderLookup {
            bundled_package_dirs: Some(vec![bundled_pkg.clone()]),
            model_arg: Some(TEST_MODEL),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
        .await
        .expect("zero-config run without config dir should load bundled packages");
        assert_eq!(
            no_cfg_runtime.extensions.package_skill_dirs,
            vec![bundled_pkg.join("skills")]
        );
        assert_eq!(
            no_cfg_runtime.extensions.prompt_dirs,
            vec![bundled_pkg.join("prompts")]
        );
        assert_eq!(
            no_cfg_runtime.extensions.instruction_files,
            vec![bundled_pkg.join("AGENTS.md")]
        );

        // Zero-config with an empty ~/.config/ox/ directory (is_empty_dir_fallback).
        let empty_user_dir = dir.path().join("empty-user-ox");
        std::fs::create_dir_all(&empty_user_dir).expect("empty user dir");
        let empty_dir_runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(empty_user_dir.join("config.toml")),
            bundled_package_dirs: Some(vec![bundled_pkg.clone()]),
            model_arg: Some(TEST_MODEL),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
        })
        .await
        .expect("zero-config run with empty config dir should load bundled packages");
        assert_eq!(
            empty_dir_runtime.extensions.package_skill_dirs,
            vec![bundled_pkg.join("skills")]
        );

        // Layered config.toml with an explicit package_root overriding bundled defaults.
        let explicit_pkg = dir.path().join("explicit-pkg");
        std::fs::create_dir_all(explicit_pkg.join("skills")).expect("explicit skill dir");
        std::fs::write(explicit_pkg.join("package.toml"), r#"name = "explicit""#)
            .expect("write explicit package.toml");

        let user_dir = dir.path().join("user-ox");
        std::fs::create_dir_all(user_dir.join("skills")).expect("user skills dir");
        std::fs::write(
            user_dir.join("config.toml"),
            formatdoc! {r#"
                default_model = "fast"
                package_roots = ["{}"]

                [providers.google]
                wire = "google"
                api_key = "test-key"

                [models.fast]
                provider = "google"
                model = "{TEST_MODEL}"
            "#, explicit_pkg.display()},
        )
        .expect("write user config.toml");

        let layered_runtime = resolve_provider(ProviderLookup {
            config_path: Some(user_dir.join("config.toml")),
            bundled_package_dirs: Some(vec![bundled_pkg.clone()]),
            ..ProviderLookup::default()
        })
        .await
        .expect("layered config should include bundled packages at lowest precedence");
        assert_eq!(
            layered_runtime.extensions.package_skill_dirs,
            vec![bundled_pkg.join("skills"), explicit_pkg.join("skills")]
        );
        assert_eq!(
            layered_runtime.extensions.user_skills_dir,
            Some(user_dir.join("skills"))
        );
    }

    #[tokio::test]
    async fn resolve_provider_supports_profiles_catalog_and_statusline() {
        let smart_model = builtin_model_id(ProviderWire::Anthropic);
        let toml = formatdoc! {r#"
            default_model = "fast"

            [profiles]
            flagship = "smart"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "test-key"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"

            [models.smart]
            provider = "anthropic"
            model = "{smart_model}"

            [statusline]
            command = ["echo", "custom-status"]
        "#};

        let by_profile = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                profile_arg: Some("flagship"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve via --profile");
        assert_eq!(by_profile.model.wire_model, smart_model);
        assert!(by_profile.model.context_window.is_some());
        assert!(by_profile.model.max_output_tokens.is_some());
        assert_eq!(
            by_profile
                .tui
                .statusline
                .get("command")
                .and_then(toml::Value::as_array)
                .map(|arr| arr
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .collect::<Vec<_>>()),
            Some(vec!["echo", "custom-status"])
        );

        let err_model_alias = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                model_arg: Some("flagship"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect_err("--model must not silently fall back to profiles");
        assert!(
            err_model_alias
                .to_string()
                .contains("model `flagship` not found"),
            "unexpected error: {err_model_alias:#}"
        );

        let err_unknown_profile = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                profile_arg: Some("unknown-profile"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect_err("unknown --profile must fail fast");
        let msg = err_unknown_profile.to_string();
        assert!(msg.contains("profile `unknown-profile` not found"), "{msg}");
        assert!(msg.contains("available profiles: flagship"), "{msg}");

        let toml_no_default = formatdoc! {r#"
            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};

        let err = resolve_provider_from_toml(
            &toml_no_default,
            ProviderLookup {
                profile_arg: Some("missing-profile"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect_err("unknown profile without profiles configured should error");
        assert!(
            err.to_string()
                .contains("profile `missing-profile` not found (no profiles configured)"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn resolve_provider_defers_tui_table_validation_and_ignores_blank_preset() {
        let base = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};

        let blank_preset = formatdoc! {r#"
            {base}
            [tui]
            preset = "   "
        "#};
        let runtime = resolve_provider_from_toml(&blank_preset, ProviderLookup::default())
            .await
            .expect("blank tui preset should be ignored");
        assert_eq!(runtime.tui.preset, None);

        let with_invalid_tui_tables = formatdoc! {r#"
            {base}
            [tui]
            preset = 123
            unknown_field = true

            [statusline]
            enabled = "yes"

            [keybindings]
            quit = 123
        "#};
        let runtime =
            resolve_provider_from_toml(&with_invalid_tui_tables, ProviderLookup::default())
                .await
                .expect("invalid TUI sections must not fail provider resolution");
        assert_eq!(runtime.model.wire_model, TEST_MODEL);
        assert!(runtime.tui.tui.contains_key("preset"));
        assert!(runtime.tui.statusline.contains_key("enabled"));
        assert!(runtime.tui.keybindings.contains_key("quit"));
    }

    #[tokio::test]
    async fn resolve_provider_reports_config_and_lookup_errors() {
        let orphan_toml = indoc! {r#"
            [models.orphan]
            provider = "missing-provider"
            model = "x"
        "#};

        let toml_cases = [
            (
                "unknown model",
                orphan_toml,
                Some("unknown"),
                "model `unknown` not found",
            ),
            (
                "unknown provider",
                orphan_toml,
                Some("orphan"),
                "provider `missing-provider` not found",
            ),
            ("missing default_model", "", None, "no default_model set"),
        ];

        for (label, toml, model_arg, expected_err) in toml_cases {
            let err = resolve_provider_from_toml(
                toml,
                ProviderLookup {
                    model_arg,
                    ..ProviderLookup::default()
                },
            )
            .await
            .expect_err("invalid config lookup should fail");
            assert!(
                err.to_string().contains(expected_err),
                "case `{label}`: expected `{expected_err}`, got `{err:#}`"
            );
        }

        let err = resolve_provider(ProviderLookup {
            config_path: Some(PathBuf::from("/nonexistent/ox-config.toml")),
            ..isolated_lookup()
        })
        .await
        .expect_err("missing config file must fail");
        assert!(err.to_string().contains("failed to read config"));
    }

    #[tokio::test]
    async fn resolve_provider_no_config_fallback_overlays_trusted_project_profiles() {
        let dir = TempDir::new().expect("tempdir");
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join(".ox").join("profiles"))
            .expect("create project profiles");
        std::fs::write(
            project_dir.join(".ox").join("profiles").join("reviewer.md"),
            indoc! {"
                ---
                description: Project reviewer
                read_only: true
                ---
                Project reviewer prompt.
            "},
        )
        .expect("write project profile");

        let fallback_trusted = resolve_provider(ProviderLookup {
            project_root: Some(project_dir.as_path()),
            model_arg: Some(TEST_MODEL),
            profile_arg: Some("reviewer"),
            api_key: Some("cli-key".into()),
            ..isolated_lookup()
        })
        .await
        .expect("no-config fallback loads trusted project profile");
        assert_eq!(
            fallback_trusted
                .active_profile()
                .and_then(|p| p.description.as_deref()),
            Some("Project reviewer")
        );
        assert_eq!(fallback_trusted.active_profile_name(), Some("reviewer"));
        assert_eq!(
            fallback_trusted
                .agent_config(None, None)
                .agent_profile
                .as_deref(),
            Some("reviewer")
        );

        let fallback_untrusted_err = resolve_provider(ProviderLookup {
            model_arg: Some(TEST_MODEL),
            profile_arg: Some("reviewer"),
            api_key: Some("cli-key".into()),
            ..isolated_lookup()
        })
        .await
        .expect_err("untrusted no-config fallback must not load .ox/profiles/");
        assert!(
            fallback_untrusted_err
                .to_string()
                .contains("profile `reviewer` not found")
        );
    }

    #[tokio::test]
    async fn resolve_provider_applies_inline_extends_and_unknown_model_overrides() {
        let builtin_id = builtin_model_id(ProviderWire::Anthropic);
        let builtin_entry = ModelCatalog::builtin()
            .get(&builtin_id)
            .expect("builtin model")
            .clone();
        let alt_builtin_id = builtin_model_id(ProviderWire::Google);
        let alt_builtin_entry = ModelCatalog::builtin()
            .get(&alt_builtin_id)
            .expect("alt builtin model")
            .clone();
        let toml = formatdoc! {r#"
            default_model = "extended"

            [providers.relay]
            wire = "anthropic"
            api_key = "relay-key"

            [models.extended]
            provider = "relay"
            model = "corp/custom-deployment"
            extends = "{builtin_id}"
            context_window = 500000
            pricing = {{ input = 2.0, output = 10.0 }}

            [models.extended_alt]
            provider = "relay"
            model = "corp/custom-deployment"
            extends = "{alt_builtin_id}"
            context_window = 250000
            pricing = {{ input = 0.75, output = 3.0 }}

            [models.brand_new]
            provider = "relay"
            model = "totally-unknown-model"
            context_window = 64000
            max_output_tokens = 4096
            pricing = {{ input = 0.5, output = 1.5 }}
        "#};

        let extended = resolve_provider_from_toml(&toml, ProviderLookup::default())
            .await
            .expect("resolve extended model");
        assert_eq!(extended.model.wire_model, "corp/custom-deployment");
        assert_eq!(
            extended.model.display_name.as_deref(),
            Some(builtin_entry.display_name())
        );
        assert_eq!(extended.model.context_window, Some(500_000));
        assert_eq!(
            extended.model.max_output_tokens,
            Some(builtin_entry.max_output_tokens)
        );
        assert_eq!(extended.model.pricing.unwrap().input, 2.0);
        let agent_cfg = extended.agent_config(None, None);
        assert_eq!(agent_cfg.context_window, Some(500_000));
        assert_eq!(agent_cfg.pricing.unwrap().output, 10.0);

        let extended_alt = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                model_arg: Some("extended_alt"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve second alias sharing wire model");
        assert_eq!(
            extended_alt.model.display_name.as_deref(),
            Some(alt_builtin_entry.display_name())
        );
        assert_eq!(extended_alt.model.context_window, Some(250_000));
        assert_eq!(extended_alt.model.pricing.unwrap().input, 0.75);

        let brand_new = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                model_arg: Some("brand_new"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve brand-new model with inline overrides");
        assert_eq!(brand_new.model.context_window, Some(64_000));
        assert_eq!(brand_new.model.max_output_tokens, Some(4_096));
        assert_eq!(brand_new.model.pricing.unwrap().input, 0.5);
        assert!(brand_new.model.catalog_model.is_none());
        let brand_new_agent = brand_new.agent_config(None, None);
        assert_eq!(brand_new_agent.context_window, Some(64_000));
        assert_eq!(brand_new_agent.pricing.unwrap().output, 1.5);

        let bad_toml = indoc! {r#"
            default_model = "broken"

            [providers.relay]
            wire = "openai"
            api_key = "relay-key"

            [models.broken]
            provider = "relay"
            model = "broken-deployment"
            extends = "does-not-exist"
        "#};
        let err = resolve_provider_from_toml(bad_toml, ProviderLookup::default())
            .await
            .expect_err("unknown extends must fail");
        assert!(format!("{err:#}").contains("does-not-exist"));
    }

    #[test]
    fn apply_provider_overrides_preserves_existing_credential_sources() {
        let mut with_key_file = empty_provider_config(ProviderWire::OpenAi);
        with_key_file.api_key_file = Some("/run/secrets/api_key".into());
        apply_provider_overrides(&mut with_key_file, None, Some("cli-key".into()));
        assert_eq!(with_key_file.api_key, None);
        assert_eq!(
            with_key_file.api_key_file.as_deref(),
            Some(std::path::Path::new("/run/secrets/api_key"))
        );

        let mut with_auth_cmd = empty_provider_config(ProviderWire::Anthropic);
        with_auth_cmd.auth_command = Some(vec!["get-token".into()]);
        apply_provider_overrides(
            &mut with_auth_cmd,
            Some("https://override.invalid".into()),
            Some("cli-key".into()),
        );
        assert_eq!(with_auth_cmd.api_key, None);
        assert_eq!(
            with_auth_cmd.base_url.as_deref(),
            Some("https://override.invalid")
        );
        assert_eq!(with_auth_cmd.auth_command, Some(vec!["get-token".into()]));

        let mut with_auth_plugin = empty_provider_config(ProviderWire::OpenAi);
        with_auth_plugin.auth_plugin = Some("test-auth".into());
        apply_provider_overrides(&mut with_auth_plugin, None, Some("cli-key".into()));
        assert_eq!(with_auth_plugin.api_key, None);
        assert_eq!(with_auth_plugin.auth_plugin.as_deref(), Some("test-auth"));

        let mut with_blank_auth_plugin = empty_provider_config(ProviderWire::OpenAi);
        with_blank_auth_plugin.auth_plugin = Some("   ".into());
        apply_provider_overrides(&mut with_blank_auth_plugin, None, Some("cli-key".into()));
        assert_eq!(with_blank_auth_plugin.api_key.as_deref(), Some("cli-key"));

        let mut with_blank_key = empty_provider_config(ProviderWire::OpenAi);
        with_blank_key.api_key = Some("   ".into());
        apply_provider_overrides(&mut with_blank_key, None, Some("cli-key".into()));
        assert_eq!(with_blank_key.api_key.as_deref(), Some("cli-key"));
    }

    #[tokio::test]
    async fn resolved_runtime_builds_cross_provider_model_resolver_and_overlays_trusted_profiles() {
        let dir = TempDir::new().expect("tempdir");
        let (cfg_path, project_dir) = write_layered_profile_fixture(dir.path());

        let untrusted = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path.clone()),
            profile_arg: Some("reviewer"),
            ..isolated_lookup()
        })
        .await
        .expect("resolve untrusted runtime");
        let untrusted_cfg = untrusted.agent_config(None, None);
        assert_eq!(
            untrusted_cfg.system.as_deref(),
            Some("Package reviewer prompt.")
        );
        assert_eq!(untrusted_cfg.max_turns, Some(6));
        assert_eq!(untrusted_cfg.pinned_context, vec!["rust".to_owned()]);
        assert_eq!(
            untrusted.subagent.profiles["reviewer"]
                .description
                .as_deref(),
            Some("Package reviewer")
        );

        let trusted = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path.clone()),
            project_root: Some(project_dir.as_path()),
            profile_arg: Some(" reviewer "),
            ..isolated_lookup()
        })
        .await
        .expect("resolve trusted runtime");
        assert_eq!(trusted.active_profile_name(), Some("reviewer"));
        let trusted_cfg = trusted.agent_config(None, None);
        assert_eq!(trusted_cfg.agent_profile.as_deref(), Some("reviewer"));

        let without_profile = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path),
            project_root: Some(project_dir.as_path()),
            ..isolated_lookup()
        })
        .await
        .expect("resolve without profile");
        assert_eq!(without_profile.active_profile_name(), None);
        assert_eq!(without_profile.agent_config(None, None).agent_profile, None);

        let fallback_with_profile = resolve_provider(ProviderLookup {
            project_root: Some(project_dir.as_path()),
            model_arg: Some(TEST_MODEL),
            profile_arg: Some(" reviewer "),
            api_key: Some("cli-key".into()),
            ..isolated_lookup()
        })
        .await
        .expect("resolve fallback with profile");
        assert_eq!(
            fallback_with_profile.active_profile_name(),
            Some("reviewer")
        );
        assert_eq!(
            fallback_with_profile
                .agent_config(None, None)
                .agent_profile
                .as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            trusted_cfg.system.as_deref(),
            Some("Project reviewer prompt.")
        );
        assert_eq!(trusted_cfg.max_turns, Some(4));
        assert_eq!(trusted_cfg.pinned_context, vec!["security".to_owned()]);
        assert_eq!(
            trusted.subagent.profiles["reviewer"].description.as_deref(),
            Some("Project reviewer")
        );

        let overridden_cfg = trusted.agent_config(Some("CLI system".to_owned()), Some(12));
        assert_eq!(overridden_cfg.system.as_deref(), Some("CLI system"));
        assert_eq!(overridden_cfg.max_turns, Some(12));

        let parent_wire =
            build_wire(None, trusted.model.provider.clone(), None).expect("parent wire");
        let resolver =
            trusted.build_model_resolver(Arc::clone(&parent_wire), Some(ReasoningEffort::Medium));
        let default_target = resolver
            .resolve(None, None, None)
            .expect("resolve default target");
        assert_eq!(
            default_target.reasoning_effort,
            Some(ReasoningEffort::Medium)
        );
        let fast = resolver
            .resolve(Some("fast"), None, None)
            .expect("resolve cross-provider fast profile");
        assert!(!Arc::ptr_eq(&fast.wire, &parent_wire));
        assert_eq!(fast.model, TEST_MODEL_ALT);
        assert_eq!(fast.max_output_tokens, Some(2048));
    }

    fn empty_provider_config(wire: ProviderWire) -> ProviderConfig {
        ProviderConfig {
            wire,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_plugin: None,
            auth_account: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            wire_hints: ox_core::config::ProviderWireHints::default(),
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            proxy_url: None,
            proxy_url_file: None,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        }
    }

    fn builtin_model_id(wire: ProviderWire) -> String {
        ModelCatalog::builtin()
            .models()
            .find(|model| model.wire == wire)
            .expect("builtin catalog should include provider wire")
            .id
            .clone()
    }

    async fn resolve_provider_from_toml(
        toml: &str,
        mut lookup: ProviderLookup<'_>,
    ) -> anyhow::Result<ResolvedRuntime> {
        let file = NamedTempFile::new().expect("create temp config");
        tokio::fs::write(file.path(), toml)
            .await
            .expect("write config");
        lookup.config_path = Some(file.path().to_path_buf());
        if lookup.bundled_package_dirs.is_none() {
            lookup.bundled_package_dirs = Some(Vec::new());
        }
        resolve_provider(lookup).await
    }

    async fn assert_clamped_efforts(
        default_cfg_path: &std::path::Path,
        project_dir: &std::path::Path,
        cases: &[(
            Option<&str>,
            Option<ReasoningEffort>,
            Option<ReasoningEffort>,
        )],
    ) {
        for &(model_arg, effort_arg, expected) in cases {
            let runtime = resolve_provider(ProviderLookup {
                default_config_path: Some(default_cfg_path.to_path_buf()),
                project_root: Some(project_dir),
                model_arg,
                reasoning_effort_arg: effort_arg,
                ..isolated_lookup()
            })
            .await
            .expect("catalog clamp");
            assert_eq!(
                runtime.model.reasoning_effort, expected,
                "{model_arg:?} / {effort_arg:?}"
            );
        }
    }

    #[tokio::test]
    async fn resolve_provider_unknown_model_lists_available_models() {
        let dir = TempDir::new().expect("tempdir");
        let with_models = dir.path().join("with-models.toml");
        std::fs::write(
            &with_models,
            formatdoc! {r#"
                [providers.demo]
                wire = "openai"
                api_key = "test-key"

                [models.alpha]
                provider = "demo"
                model = "{TEST_MODEL}"

                [models.beta]
                provider = "demo"
                model = "{TEST_MODEL_ALT}"
            "#},
        )
        .expect("write config with models");

        let err = resolve_provider(ProviderLookup {
            config_path: Some(with_models),
            model_arg: Some("missing-model"),
            ..isolated_lookup()
        })
        .await
        .expect_err("unknown model must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("model `missing-model` not found")
                && msg.contains("(available models: alpha, beta)"),
            "unexpected error: {msg}"
        );

        let empty_models = dir.path().join("empty-models.toml");
        std::fs::write(
            &empty_models,
            indoc! {r#"
                [providers.demo]
                wire = "openai"
                api_key = "test-key"
            "#},
        )
        .expect("write config without models");

        let empty_err = resolve_provider(ProviderLookup {
            config_path: Some(empty_models),
            model_arg: Some("missing-model"),
            ..isolated_lookup()
        })
        .await
        .expect_err("unknown model with empty models must fail");
        let empty_msg = empty_err.to_string();
        assert!(
            empty_msg.contains("model `missing-model` not found")
                && empty_msg.contains("(no models configured)"),
            "unexpected error: {empty_msg}"
        );
    }

    #[tokio::test]
    async fn resolve_provider_honors_default_profile_no_profile_precedence_and_model_roles() {
        let dir = TempDir::new().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            formatdoc! {r#"
                default_model = "@flagship"
                default_profile = "coding"

                [model_roles]
                flagship = "primary"
                mini = "helper"

                [providers.openai]
                wire = "openai"
                api_key = "openai-key"

                [models.primary]
                provider = "openai"
                model = "{TEST_MODEL}"

                [models.helper]
                provider = "openai"
                model = "{TEST_MODEL_ALT}"

                [profiles.coding]
                model = "@mini"

                [profiles.writing]
                model = "@prose"

                [profiles.writing.model_roles]
                prose = "helper"
            "#},
        )
        .expect("write config");

        let from_default = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path.clone()),
            ..isolated_lookup()
        })
        .await
        .expect("default_profile activates automatically");
        assert_eq!(from_default.active_profile_name(), Some("coding"));
        assert_eq!(from_default.model.wire_model, TEST_MODEL_ALT);

        let from_explicit = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path.clone()),
            profile_arg: Some("writing"),
            ..isolated_lookup()
        })
        .await
        .expect("--profile overrides default_profile and resolves profile model_roles");
        assert_eq!(from_explicit.active_profile_name(), Some("writing"));
        assert_eq!(from_explicit.model.wire_model, TEST_MODEL_ALT);

        let from_no_profile = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path.clone()),
            no_profile: true,
            ..isolated_lookup()
        })
        .await
        .expect("--no-profile clears default_profile and uses default_model @flagship");
        assert_eq!(from_no_profile.active_profile_name(), None);
        assert_eq!(from_no_profile.model.wire_model, TEST_MODEL);

        let from_cli_role = resolve_provider(ProviderLookup {
            config_path: Some(cfg_path),
            no_profile: true,
            model_arg: Some("@mini"),
            ..isolated_lookup()
        })
        .await
        .expect("--model @mini resolves via base model_roles");
        assert_eq!(from_cli_role.model.wire_model, TEST_MODEL_ALT);
    }

    #[test]
    fn format_catalog_error_hints_sync_when_cache_missing_for_partial_overlay() {
        let dir = TempDir::new().expect("tempdir");
        let cache_path = dir.path().join("models.toml");
        let missing_sources = CatalogSources {
            cache_path: Some(cache_path.clone()),
            user_path: None,
            project_path: None,
        };
        let incomplete = CatalogError::IncompleteModel {
            path: None,
            id: "synced-only-model".to_owned(),
            missing: vec!["provider_wire", "context_window", "max_output_tokens"],
        };

        let missing_msg = format_catalog_error(&incomplete, &missing_sources);
        assert_eq!(
            missing_msg,
            format!(
                "{incomplete}. Synced model catalog cache not found. Run `ox models sync` to populate it"
            )
        );

        let no_cache_sources = CatalogSources::default();
        assert_eq!(
            format_catalog_error(&incomplete, &no_cache_sources),
            incomplete.to_string()
        );

        let toml_err = ModelCatalog::from_toml("not = [valid").unwrap_err();
        assert_eq!(
            format_catalog_error(&toml_err, &missing_sources),
            toml_err.to_string()
        );

        std::fs::write(&cache_path, "").expect("write empty cache");
        let present_msg = format_catalog_error(&incomplete, &missing_sources);
        assert_eq!(present_msg, incomplete.to_string());
    }

    fn isolated_lookup<'a>() -> ProviderLookup<'a> {
        ProviderLookup {
            bundled_package_dirs: Some(Vec::new()),
            ..ProviderLookup::default()
        }
    }

    fn write_layered_profile_fixture(root: &std::path::Path) -> (PathBuf, PathBuf) {
        let pkg = root.join("pkg");
        let project_dir = root.join("project");
        std::fs::create_dir_all(pkg.join("profiles")).expect("create pkg profiles");
        std::fs::create_dir_all(project_dir.join(".ox").join("profiles"))
            .expect("create project profiles");
        std::fs::write(
            pkg.join("profiles").join("reviewer.md"),
            indoc! {"
                ---
                description: Package reviewer
                read_only: true
                max_turns: 6
                reasoning_effort: low
                skills:
                  - rust
                ---
                Package reviewer prompt.
            "},
        )
        .expect("write pkg profile");
        std::fs::write(
            project_dir.join(".ox").join("profiles").join("reviewer.md"),
            indoc! {"
                ---
                description: Project reviewer
                read_only: true
                max_turns: 4
                skills:
                  - security
                ---
                Project reviewer prompt.
            "},
        )
        .expect("write project profile");
        let cfg_path = root.join("config.toml");
        let pkg_dir = pkg.display();
        std::fs::write(
            &cfg_path,
            formatdoc! {r#"
                default_model = "primary"
                package_roots = ["{pkg_dir}"]

                [providers.openai]
                wire = "openai"
                api_key = "openai-key"

                [providers.anthropic]
                wire = "anthropic"
                api_key = "anthropic-key"

                [models.primary]
                provider = "openai"
                model = "{TEST_MODEL}"

                [models.helper]
                provider = "anthropic"
                model = "{TEST_MODEL_ALT}"
                max_output_tokens = 2048

                [profiles]
                fast = "helper"
            "#},
        )
        .expect("write config");
        (cfg_path, project_dir)
    }
}
