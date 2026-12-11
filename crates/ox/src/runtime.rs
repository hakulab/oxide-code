//! Configuration, provider, model catalog, theme, and working directory resolution.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use ox_core::agent::AgentConfig;
use ox_core::catalog::{CatalogModel, ModelCatalog};
use ox_core::client::anthropic::AnthropicWire;
use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{ReasoningEffort, Wire};
use ox_core::config::{
    AttachmentsConfig, CompactionConfig, Config, LoadedConfig, ProviderConfig, ProviderWire,
};
use ox_core::hooks::HookConfig;
use ox_core::memory::MemoryConfig;
use ox_core::plugin::PluginConfig;
use ox_tui::{
    KeybindingsConfig, StatusLineConfig, Theme, load_builtin_tui_preset, load_tui_preset_file,
    parse_keybindings_table, resolve_tui_config,
};

const CONFIG_DIR_NAME: &str = "ox";
const CONFIG_FILENAME: &str = "config.toml";
const MODELS_FILENAME: &str = "models.toml";

#[derive(Debug)]
pub(crate) struct ModelRuntime {
    pub(crate) provider: ProviderConfig,
    pub(crate) wire_model: String,
    pub(crate) display_name: Option<String>,
    pub(crate) max_output_tokens: Option<u32>,
    pub(crate) context_window: Option<u64>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) catalog_model: Option<CatalogModel>,
}

#[derive(Debug, Default)]
pub(crate) struct WorkspaceExtensions {
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) plugins: Vec<PluginConfig>,
    pub(crate) memory: MemoryConfig,
    pub(crate) attachments: AttachmentsConfig,
    pub(crate) compaction: CompactionConfig,
}

#[derive(Debug, Default)]
pub(crate) struct TuiRuntime {
    pub(crate) theme: Option<String>,
    pub(crate) preset: Option<String>,
    pub(crate) statusline: StatusLineConfig,
    pub(crate) keybindings: KeybindingsConfig,
    pub(crate) config: toml::Table,
}

#[derive(Debug)]
pub(crate) struct ResolvedRuntime {
    pub(crate) model: ModelRuntime,
    pub(crate) extensions: WorkspaceExtensions,
    pub(crate) tui: TuiRuntime,
}

impl ResolvedRuntime {
    pub(crate) fn agent_config(&self, system: Option<String>, max_turns: usize) -> AgentConfig {
        AgentConfig {
            model: self.model.wire_model.clone(),
            system,
            max_output_tokens: self.model.max_output_tokens,
            reasoning_effort: self.model.reasoning_effort,
            max_turns,
            context_window: self.model.context_window,
            compaction: self.extensions.compaction.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct ProviderLookup<'a> {
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) default_config_path: Option<PathBuf>,
    pub(crate) project_root: Option<&'a Path>,
    pub(crate) model_arg: Option<&'a str>,
    pub(crate) profile_arg: Option<&'a str>,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) reasoning_effort_arg: Option<ReasoningEffort>,
}

pub(crate) fn build_wire(provider_cfg: ProviderConfig) -> Result<Arc<dyn Wire>> {
    let wire: Arc<dyn Wire> = match provider_cfg.wire {
        ProviderWire::Anthropic => Arc::new(AnthropicWire::new(provider_cfg)?),
        ProviderWire::Google => Arc::new(GoogleWire::new(provider_cfg)?),
        ProviderWire::OpenAi => Arc::new(OpenAiWire::new(provider_cfg)?),
    };
    Ok(wire)
}

pub(crate) fn resolve_theme(theme: Option<&str>) -> Result<Theme> {
    match theme {
        Some(spec) => {
            if let Some(builtin) = Theme::by_name(spec) {
                Ok(builtin)
            } else {
                Theme::load_file(spec).with_context(|| format!("failed to load theme `{spec}`"))
            }
        }

        None => Ok(Theme::default()),
    }
}

pub(crate) fn resolve_tui_preset(preset: Option<&str>) -> Result<Option<toml::Table>> {
    match preset {
        Some(spec) => {
            if let Some(builtin) = load_builtin_tui_preset(spec) {
                Ok(Some(builtin))
            } else {
                load_tui_preset_file(spec)
                    .map(Some)
                    .with_context(|| format!("failed to load TUI preset `{spec}`"))
            }
        }

        None => Ok(None),
    }
}

pub(crate) fn resolve_workdir(cwd: Option<PathBuf>) -> Result<PathBuf> {
    let workdir = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    if !workdir.is_dir() {
        bail!(
            "working directory does not exist or is not a directory: {}",
            workdir.display()
        );
    }
    Ok(workdir)
}

pub(crate) fn resolve_reasoning_effort(
    project_root: Option<&Path>,
    model_id: &str,
    cli_effort: Option<ReasoningEffort>,
    runtime_effort: Option<ReasoningEffort>,
) -> Result<Option<ReasoningEffort>> {
    let requested = cli_effort.or(runtime_effort);
    if requested.is_none() {
        return Ok(None);
    }
    let user_path =
        ox_sys::xdg::config_home().map(|dir| dir.join(CONFIG_DIR_NAME).join(MODELS_FILENAME));
    let catalog = load_model_catalog(user_path.as_deref(), project_root)?;
    Ok(catalog.clamp_reasoning_effort(model_id, requested))
}

pub(crate) fn resolve_default_config_path() -> Option<PathBuf> {
    resolve_default_config_path_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn resolve_default_config_path_from(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    ox_sys::xdg::config_home_from(xdg_config_home, home)
        .map(|dir| dir.join(CONFIG_DIR_NAME).join(CONFIG_FILENAME))
}

pub(crate) async fn resolve_provider(mut lookup: ProviderLookup<'_>) -> Result<ResolvedRuntime> {
    let user_catalog_path = user_catalog_path_from_config(lookup.default_config_path.as_deref());
    let catalog = load_model_catalog(user_catalog_path.as_deref(), lookup.project_root)?;

    if let Some(source) =
        resolve_config_source(lookup.config_path.take(), lookup.default_config_path.take())
    {
        let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
        let path = match &source {
            ConfigSource::File(path) | ConfigSource::Dir(path) => path.clone(),
        };
        let loaded = tokio::task::spawn_blocking(move || match source {
            ConfigSource::File(file) => Config::load_from_file(&file),
            ConfigSource::Dir(dir) => Config::load_from_dir(&dir),
        })
        .await
        .context("config loader task panicked")?
        .with_context(|| format!("failed to read config {}", path.display()))?;

        if !is_dir_fallback
            || !loaded.sources.is_empty()
            || !loaded.package_roots.is_empty()
            || !loaded.themes.is_empty()
            || !loaded.tui_presets.is_empty()
        {
            return resolve_runtime_from_config(loaded, &path, lookup, &catalog);
        }
    }

    let model = lookup
        .model_arg
        .context("pass --model <id>, --config <path>, or configure ~/.config/ox/config.toml with default_model")?
        .to_owned();
    let catalog_entry = catalog.get(&model);
    let reasoning_effort = catalog.clamp_reasoning_effort(&model, lookup.reasoning_effort_arg);

    Ok(ResolvedRuntime {
        model: ModelRuntime {
            provider: ProviderConfig {
                wire: ProviderWire::Google,
                base_url: lookup.base_url,
                api_key: lookup.api_key,
                api_key_file: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
            wire_model: model,
            display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
            max_output_tokens: catalog_entry.map(|entry| entry.max_output_tokens),
            context_window: catalog_entry.map(|entry| u64::from(entry.context_window)),
            reasoning_effort,
            catalog_model: catalog_entry.cloned(),
        },
        extensions: WorkspaceExtensions::default(),
        tui: TuiRuntime::default(),
    })
}

fn resolve_runtime_from_config(
    mut loaded: LoadedConfig,
    path: &Path,
    lookup: ProviderLookup<'_>,
    catalog: &ModelCatalog,
) -> Result<ResolvedRuntime> {
    let resolved_theme = loaded.config.theme.as_deref().map(|theme| {
        loaded
            .resolve_theme(theme)
            .map_or_else(|| theme.to_owned(), |p| p.display().to_string())
    });
    let mut tui_config = std::mem::take(&mut loaded.config.tui);
    let resolved_tui_preset = match tui_config.remove("preset") {
        Some(toml::Value::String(preset)) => {
            let trimmed = preset.trim();
            (!trimmed.is_empty()).then(|| {
                loaded
                    .resolve_tui_preset(trimmed)
                    .map_or_else(|| trimmed.to_owned(), |p| p.display().to_string())
            })
        }
        Some(other) => {
            bail!(
                "invalid `[tui]` configuration in {}: `preset` must be a string, got {}",
                path.display(),
                other.type_str()
            );
        }
        None => None,
    };
    _ = resolve_tui_config(None, None, &tui_config)
        .with_context(|| format!("invalid `[tui]` configuration in {}", path.display()))?;
    let cfg = loaded.config;

    let model_key = select_model_key(&cfg, path, lookup.model_arg, lookup.profile_arg)?;
    let model_cfg = cfg
        .models
        .get(model_key)
        .with_context(|| format!("model `{model_key}` not found in {}", path.display()))?;
    let mut provider_cfg = cfg
        .providers
        .get(&model_cfg.provider)
        .with_context(|| {
            format!(
                "provider `{}` not found in {}",
                model_cfg.provider,
                path.display()
            )
        })?
        .clone();
    apply_provider_overrides(&mut provider_cfg, lookup.base_url, lookup.api_key);

    let catalog_entry = catalog.get(&model_cfg.model);
    let max_output_tokens = model_cfg
        .max_output_tokens
        .or_else(|| catalog_entry.map(|entry| entry.max_output_tokens));
    let context_window = catalog_entry.map(|entry| u64::from(entry.context_window));
    let reasoning_effort = catalog.clamp_reasoning_effort(
        &model_cfg.model,
        lookup.reasoning_effort_arg.or(model_cfg.reasoning_effort),
    );

    let statusline = StatusLineConfig::from_toml_table(cfg.statusline)
        .with_context(|| format!("invalid `[statusline]` configuration in {}", path.display()))?;
    let keybindings = parse_keybindings_table(cfg.keybindings).with_context(|| {
        format!(
            "invalid `[keybindings]` configuration in {}",
            path.display()
        )
    })?;

    Ok(ResolvedRuntime {
        model: ModelRuntime {
            provider: provider_cfg,
            wire_model: model_cfg.model.clone(),
            display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
            max_output_tokens,
            context_window,
            reasoning_effort,
            catalog_model: catalog_entry.cloned(),
        },
        extensions: WorkspaceExtensions {
            hooks: cfg.hooks,
            plugins: cfg.plugins,
            memory: cfg.memory,
            attachments: cfg.attachments,
            compaction: cfg.compaction,
        },
        tui: TuiRuntime {
            theme: resolved_theme,
            preset: resolved_tui_preset,
            statusline,
            keybindings,
            config: tui_config,
        },
    })
}

fn select_model_key<'a>(
    cfg: &'a Config,
    path: &Path,
    model_arg: Option<&'a str>,
    profile_arg: Option<&'a str>,
) -> Result<&'a str> {
    match (model_arg, profile_arg) {
        (Some(name), _) => {
            if cfg.models.contains_key(name) {
                Ok(name)
            } else {
                Ok(cfg.profiles.get(name).map_or(name, String::as_str))
            }
        }

        (None, Some(profile)) => cfg.resolve_profile(profile).with_context(|| {
            format!(
                "profile `{profile}` not found and no default_model set in {}",
                path.display()
            )
        }),

        (None, None) => cfg.default_model.as_deref().with_context(|| {
            format!(
                "no --model specified and no default_model set in {}",
                path.display()
            )
        }),
    }
}

fn apply_provider_overrides(
    provider_cfg: &mut ProviderConfig,
    base_url: Option<String>,
    api_key: Option<String>,
) {
    if let Some(url) = base_url {
        provider_cfg.base_url = Some(url);
    }
    let has_config_credentials = provider_cfg.api_key.is_some()
        || provider_cfg.api_key_file.is_some()
        || provider_cfg.auth_command.is_some();
    if !has_config_credentials && let Some(key) = api_key {
        provider_cfg.api_key = Some(key);
    }
}

enum ConfigSource {
    File(PathBuf),
    Dir(PathBuf),
}

fn resolve_config_source(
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

fn load_model_catalog(
    user_catalog_path: Option<&Path>,
    project_root: Option<&Path>,
) -> Result<ModelCatalog> {
    let project_path = project_catalog_path(project_root);
    Ok(ModelCatalog::load_from(
        user_catalog_path,
        project_path.as_deref(),
    )?)
}

fn user_catalog_path_from_config(config_path: Option<&Path>) -> Option<PathBuf> {
    config_path
        .and_then(Path::parent)
        .map(|dir| dir.join(MODELS_FILENAME))
}

fn project_catalog_path(project_root: Option<&Path>) -> Option<PathBuf> {
    project_root.map(|root| root.join(".ox").join(MODELS_FILENAME))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    use indoc::{formatdoc, indoc};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::ReasoningEffort;
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
    use ox_tui::Theme;
    use tempfile::{NamedTempFile, TempDir};

    use super::{
        ProviderLookup, ResolvedRuntime, apply_provider_overrides, build_wire,
        resolve_default_config_path_from, resolve_provider, resolve_reasoning_effort,
        resolve_theme, resolve_tui_preset, resolve_workdir,
    };

    #[test]
    fn build_wire_constructs_all_provider_wires() {
        for wire in [
            ProviderWire::Anthropic,
            ProviderWire::Google,
            ProviderWire::OpenAi,
        ] {
            let cfg = empty_provider_config(wire);
            build_wire(cfg).expect("wire should construct");
        }
    }

    #[test]
    fn resolve_theme_loads_builtin_file_and_rejects_invalid() {
        assert_eq!(
            resolve_theme(None).expect("default theme"),
            Theme::default()
        );
        assert_eq!(
            resolve_theme(Some("catppuccin-mocha")).expect("builtin theme"),
            Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha")
        );

        let file = NamedTempFile::new().expect("create temp theme file");
        std::fs::write(
            file.path(),
            indoc! {r#"
                inherits = "catppuccin-latte"

                [chrome.border]
                fg = "cyan"
            "#},
        )
        .expect("write theme file");
        let loaded =
            resolve_theme(Some(file.path().to_str().expect("utf8 path"))).expect("file theme");
        assert_ne!(loaded, Theme::default());

        let err = resolve_theme(Some("/nonexistent/ox-theme.toml"))
            .expect_err("missing theme file must fail");
        assert!(err.to_string().contains("failed to load theme"));
    }

    #[test]
    fn resolve_tui_preset_loads_builtin_file_and_rejects_invalid() {
        assert_eq!(resolve_tui_preset(None).expect("none preset"), None);

        for name in ["default", "ascii", "nerd"] {
            let patch = resolve_tui_preset(Some(name))
                .expect("built-in preset")
                .expect("built-in preset patch");
            assert!(!patch.is_empty(), "built-in preset `{name}`");
        }

        let file = NamedTempFile::new().expect("create temp preset file");
        std::fs::write(
            file.path(),
            indoc! {r#"
                inherits = "ascii"

                [input]
                prompt = "$ "
            "#},
        )
        .expect("write preset file");
        let file_preset = resolve_tui_preset(Some(file.path().to_str().expect("utf8 path")))
            .expect("file preset")
            .expect("file preset table");
        assert_eq!(
            file_preset
                .get("input")
                .and_then(|v| v.get("prompt"))
                .and_then(toml::Value::as_str),
            Some("$ ")
        );

        for invalid in ["nonexistent-preset", "/nonexistent/ox-tui.toml"] {
            let err = resolve_tui_preset(Some(invalid)).expect_err("invalid preset must fail");
            assert!(
                err.to_string().contains("failed to load TUI preset"),
                "invalid `{invalid}`: {err:#}"
            );
        }
    }

    #[test]
    fn resolve_workdir_validates_directory() {
        let dir = resolve_workdir(None).expect("default cwd should resolve");
        assert!(dir.is_dir());

        let err = resolve_workdir(Some(PathBuf::from("/nonexistent/ox-workdir")))
            .expect_err("nonexistent directory must fail");
        assert!(err.to_string().contains("does not exist"));
    }

    #[test]
    fn resolve_reasoning_effort_prefers_cli_and_clamps_to_project_catalog() {
        let project_dir = TempDir::new().expect("project tempdir");
        let project_ox = project_dir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        std::fs::write(
            project_ox.join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "bounded-model"
                provider_wire = "openai"
                context_window = 64000
                max_output_tokens = 4096
                supports_reasoning = true
                supported_efforts = ["low", "medium"]
            "#},
        )
        .expect("write project models.toml");

        assert_eq!(
            resolve_reasoning_effort(Some(project_dir.path()), "bounded-model", None, None)
                .expect("none effort"),
            None
        );
        assert_eq!(
            resolve_reasoning_effort(
                Some(project_dir.path()),
                "bounded-model",
                None,
                Some(ReasoningEffort::Xhigh),
            )
            .expect("clamped runtime effort"),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(
            resolve_reasoning_effort(
                Some(project_dir.path()),
                "bounded-model",
                Some(ReasoningEffort::Low),
                Some(ReasoningEffort::Xhigh),
            )
            .expect("cli effort overrides runtime"),
            Some(ReasoningEffort::Low)
        );
    }

    #[test]
    fn resolve_default_config_path_from_follows_xdg_precedence() {
        let cases = [
            (
                "xdg set",
                Some("/xdg/config"),
                Some("/home/user"),
                Some("/xdg/config/ox/config.toml"),
            ),
            (
                "empty xdg falls back to home",
                Some(""),
                Some("/home/user"),
                Some("/home/user/.config/ox/config.toml"),
            ),
            (
                "unset xdg falls back to home",
                None,
                Some("/home/user"),
                Some("/home/user/.config/ox/config.toml"),
            ),
            ("empty home returns none", None, Some(""), None),
            ("both unset returns none", None, None, None),
        ];

        for (label, xdg, home, expected) in cases {
            assert_eq!(
                resolve_default_config_path_from(xdg.map(OsStr::new), home.map(OsStr::new)),
                expected.map(PathBuf::from),
                "case: {label}"
            );
        }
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
            matcher = "bash"
            command = ["sh", "-c", "exit 0"]

            [[plugins]]
            name = "demo"
            command = ["sh", "-c", "exit 0"]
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
            ..ProviderLookup::default()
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

        let err = resolve_provider(ProviderLookup::default())
            .await
            .expect_err("missing model without config must fail");
        assert!(err.to_string().contains("pass --model"));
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
            ..ProviderLookup::default()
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
            ..ProviderLookup::default()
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
            ..ProviderLookup::default()
        })
        .await
        .expect_err("missing explicit config must fail");
        assert!(err.to_string().contains("failed to read config"));

        let runtime = resolve_provider(ProviderLookup {
            default_config_path: Some(PathBuf::from("/nonexistent/default-ox.toml")),
            model_arg: Some(TEST_MODEL),
            api_key: Some("cli-key".into()),
            ..ProviderLookup::default()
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
            ..ProviderLookup::default()
        })
        .await
        .expect("resolve runtime with discovered tui preset");
        assert_eq!(
            runtime.tui.preset.as_deref(),
            Some(root.join("tui/custom.toml").to_string_lossy().as_ref())
        );
        let discovered_preset = resolve_tui_preset(runtime.tui.preset.as_deref())
            .expect("discovered preset")
            .expect("discovered preset table");
        assert_eq!(
            discovered_preset
                .get("glyphs")
                .and_then(|v| v.get("tool_ok"))
                .and_then(toml::Value::as_str),
            Some("DONE")
        );
    }

    #[tokio::test]
    async fn resolve_provider_clamps_reasoning_effort_across_user_and_project_catalogs() {
        use ReasoningEffort::{High, Low, Medium, Xhigh};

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
            ..ProviderLookup::default()
        })
        .await
        .expect("load directory-only default config root");
        assert_eq!(runtime.model.provider.wire, ProviderWire::OpenAi);
        assert_eq!(runtime.model.provider.api_key.as_deref(), Some("dir-key"));
        assert_eq!(runtime.model.wire_model, TEST_MODEL);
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
            by_profile.tui.statusline.command,
            Some(vec!["echo".into(), "custom-status".into()])
        );

        let by_model_alias = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                model_arg: Some("flagship"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("resolve profile name via --model");
        assert_eq!(by_model_alias.model.wire_model, smart_model);

        let fallback_profile = resolve_provider_from_toml(
            &toml,
            ProviderLookup {
                profile_arg: Some("unknown-profile"),
                ..ProviderLookup::default()
            },
        )
        .await
        .expect("unknown profile falls back to default_model");
        assert_eq!(fallback_profile.model.wire_model, TEST_MODEL);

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
        .expect_err("unknown profile without default_model should error");
        assert!(
            err.to_string()
                .contains("profile `missing-profile` not found"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn resolve_provider_validates_tui_tables_and_ignores_blank_preset() {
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

        let invalid_tables = [
            (
                "invalid `[tui]` configuration",
                indoc! {"
                    [tui]
                    unknown_field = true
                "},
            ),
            (
                "invalid `[statusline]` configuration",
                indoc! {r#"
                    [statusline]
                    enabled = "yes"
                "#},
            ),
            (
                "invalid `[keybindings]` configuration",
                indoc! {"
                    [keybindings]
                    quit = 123
                "},
            ),
        ];

        for (expected_msg, section) in invalid_tables {
            let raw_toml = format!("{base}\n{section}");
            let err = resolve_provider_from_toml(&raw_toml, ProviderLookup::default())
                .await
                .expect_err(expected_msg);
            assert!(
                err.to_string().contains(expected_msg),
                "expected `{expected_msg}`, got `{err:#}`"
            );
        }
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
            ..ProviderLookup::default()
        })
        .await
        .expect_err("missing config file must fail");
        assert!(err.to_string().contains("failed to read config"));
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
    }

    fn empty_provider_config(wire: ProviderWire) -> ProviderConfig {
        ProviderConfig {
            wire,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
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
                ..ProviderLookup::default()
            })
            .await
            .expect("catalog clamp");
            assert_eq!(
                runtime.model.reasoning_effort, expected,
                "{model_arg:?} / {effort_arg:?}"
            );
        }
    }
}
