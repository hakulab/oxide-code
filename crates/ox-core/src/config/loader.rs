//! Layered configuration directory and declarative package root loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::compaction::RawCompactionConfig;
use super::{
    AttachmentPolicy, Config, ConfigError, DEFAULT_MAX_ATTACHMENT_BYTES, ModelConfig,
    ProviderConfig,
};
use crate::hooks::HookConfig;
use crate::memory::MemoryMode;
use crate::plugin::PluginConfig;

/// Optional `package.toml` manifest inside a package root directory.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// Optional human-readable package name, defaulting to the root directory name.
    pub name: Option<String>,
}

/// Discovered declarative package root and its standard resource locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRoot {
    /// Package name from `package.toml` or the root directory name.
    pub name: String,
    /// Configured path to the package root.
    pub root: PathBuf,
    /// Canonicalized path used for symlink-safe deduplication.
    pub canonical_root: PathBuf,
    /// Optional `skills/` directory inside the package root.
    pub skills_dir: Option<PathBuf>,
    /// Optional `prompts/` directory inside the package root.
    pub prompts_dir: Option<PathBuf>,
    /// Optional `AGENTS.md` instructions file inside the package root.
    pub instructions_file: Option<PathBuf>,
    /// Theme files discovered under `themes/<name>.toml`, keyed by file stem.
    pub themes: BTreeMap<String, PathBuf>,
    /// TUI preset files discovered under `tui/<name>.toml`, keyed by file stem.
    pub tui_presets: BTreeMap<String, PathBuf>,
}

/// Result of loading a layered configuration root and any declared package roots.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LoadedConfig {
    /// Final merged configuration.
    pub config: Config,
    /// Ordered list of TOML files loaded (lowest to highest precedence).
    pub sources: Vec<PathBuf>,
    /// Discovered package roots in precedence order, deduplicated by canonical path.
    pub package_roots: Vec<PackageRoot>,
    /// Discovered `themes/<name>.toml` files across package roots and the config root.
    pub themes: BTreeMap<String, PathBuf>,
    /// Discovered `tui/<name>.toml` preset files across package roots and the config root.
    pub tui_presets: BTreeMap<String, PathBuf>,
}

impl LoadedConfig {
    /// Resolves a bare theme name against discovered `themes/<name>.toml` files.
    #[must_use]
    pub fn resolve_theme(&self, name: &str) -> Option<&Path> {
        self.themes.get(name).map(PathBuf::as_path)
    }

    /// Resolves a bare TUI preset name against discovered `tui/<name>.toml` files.
    #[must_use]
    pub fn resolve_tui_preset(&self, name: &str) -> Option<&Path> {
        self.tui_presets.get(name).map(PathBuf::as_path)
    }

    /// Returns all discovered `skills/` directories from package roots in precedence order.
    #[must_use]
    pub fn skill_dirs(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.skills_dir.clone())
            .collect()
    }

    /// Returns all discovered `prompts/` directories from package roots in precedence order.
    #[must_use]
    pub fn prompt_dirs(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.prompts_dir.clone())
            .collect()
    }

    /// Returns all discovered `AGENTS.md` files from package roots in precedence order.
    #[must_use]
    pub fn instruction_files(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.instructions_file.clone())
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawMemoryConfig {
    pub(super) mode: Option<MemoryMode>,
    pub(super) dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawAttachmentsConfig {
    pub(super) policy: Option<AttachmentPolicy>,
    pub(super) max_bytes: Option<usize>,
    #[serde(default)]
    pub(super) converters: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawConfig {
    #[serde(default)]
    pub(super) providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub(super) models: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub(super) profiles: BTreeMap<String, String>,
    pub(super) default_model: Option<String>,
    pub(super) theme: Option<String>,
    #[serde(default)]
    pub(super) tui: toml::Table,
    #[serde(default)]
    pub(super) statusline: toml::Table,
    #[serde(default)]
    pub(super) keybindings: toml::Table,
    #[serde(default)]
    pub(super) hooks: Vec<HookConfig>,
    #[serde(default)]
    pub(super) plugins: Vec<PluginConfig>,
    pub(super) memory: Option<RawMemoryConfig>,
    pub(super) attachments: Option<RawAttachmentsConfig>,
    pub(super) compaction: Option<RawCompactionConfig>,
    #[serde(default)]
    pub(super) package_roots: Vec<PathBuf>,
}

impl From<Config> for RawConfig {
    fn from(cfg: Config) -> Self {
        let memory =
            (cfg.memory.dir.is_some() || cfg.memory.mode != MemoryMode::default()).then(|| {
                RawMemoryConfig {
                    mode: (cfg.memory.mode != MemoryMode::default()).then_some(cfg.memory.mode),
                    dir: cfg.memory.dir,
                }
            });
        let attachments = (cfg.attachments.policy != AttachmentPolicy::default()
            || cfg.attachments.max_bytes != DEFAULT_MAX_ATTACHMENT_BYTES
            || !cfg.attachments.converters.is_empty())
        .then(|| RawAttachmentsConfig {
            policy: (cfg.attachments.policy != AttachmentPolicy::default())
                .then_some(cfg.attachments.policy),
            max_bytes: (cfg.attachments.max_bytes != DEFAULT_MAX_ATTACHMENT_BYTES)
                .then_some(cfg.attachments.max_bytes),
            converters: cfg.attachments.converters,
        });
        let compaction = cfg.compaction.into_raw();

        Self {
            providers: cfg.providers,
            models: cfg.models,
            profiles: cfg.profiles,
            default_model: cfg.default_model,
            theme: cfg.theme,
            tui: cfg.tui,
            statusline: cfg.statusline,
            keybindings: cfg.keybindings,
            hooks: cfg.hooks,
            plugins: cfg.plugins,
            memory,
            attachments,
            compaction,
            package_roots: cfg.package_roots,
        }
    }
}

enum ConfigLayer {
    Raw(Box<RawConfig>),
    Provider(String, ProviderConfig),
    Model(String, ModelConfig),
    Profile(String, String),
    Hook(HookConfig),
    Plugin(PluginConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ProfileFile {
    model: String,
}

pub(super) fn load_from_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let root_dir = path.parent().unwrap_or_else(|| Path::new("."));
    load_layered_root(root_dir, Some(path))
}

pub(super) fn load_from_dir(root: &Path) -> Result<LoadedConfig, ConfigError> {
    let default_file = root.join("config.toml");
    let explicit = path_entry_exists(&default_file).then_some(default_file);
    load_layered_root(root, explicit.as_deref())
}

fn load_layered_root(
    root_dir: &Path,
    config_file: Option<&Path>,
) -> Result<LoadedConfig, ConfigError> {
    let mut user_layers = Vec::new();
    let mut user_sources = Vec::new();
    let mut user_themes = BTreeMap::new();
    let mut user_tui_presets = BTreeMap::new();

    if let Some(path) = config_file {
        let parsed: RawConfig = read_toml_file(path)?;
        user_layers.push(ConfigLayer::Raw(Box::new(parsed)));
        user_sources.push(path.to_path_buf());
    }

    load_root_fragments(
        root_dir,
        None,
        &mut user_layers,
        &mut user_sources,
        &mut user_themes,
        &mut user_tui_presets,
    )?;

    let mut user_package_roots = Vec::new();
    for layer in &user_layers {
        if let ConfigLayer::Raw(raw) = layer {
            for root in &raw.package_roots {
                if !user_package_roots.contains(root) {
                    user_package_roots.push(root.clone());
                }
            }
        }
    }

    let mut final_cfg = Config::default();
    let mut all_sources = Vec::new();
    let mut all_themes = BTreeMap::new();
    let mut all_tui_presets = BTreeMap::new();
    let mut discovered_packages = Vec::new();
    let mut seen_canonical = BTreeSet::new();

    for raw_pkg_path in &user_package_roots {
        let resolved = if raw_pkg_path.is_absolute() {
            raw_pkg_path.clone()
        } else {
            root_dir.join(raw_pkg_path)
        };
        let canonical = fs::canonicalize(&resolved).map_err(|source| ConfigError::ReadDir {
            path: resolved.clone(),
            source,
        })?;
        if !seen_canonical.insert(canonical.clone()) {
            continue;
        }

        let pkg = load_package_root(&resolved, canonical, &mut final_cfg, &mut all_sources)?;
        all_themes.extend(pkg.themes.clone());
        all_tui_presets.extend(pkg.tui_presets.clone());
        discovered_packages.push(pkg);
    }

    // Apply user layers directly onto package defaults without round-tripping through `Config`
    // so explicit user fields equal to `Default` (e.g. `[compaction] enabled = true`) still
    // override package settings.
    for layer in user_layers {
        apply_layer(&mut final_cfg, layer);
    }
    all_sources.extend(user_sources);
    all_themes.extend(user_themes);
    all_tui_presets.extend(user_tui_presets);

    Ok(LoadedConfig {
        config: final_cfg,
        sources: all_sources,
        package_roots: discovered_packages,
        themes: all_themes,
        tui_presets: all_tui_presets,
    })
}

fn apply_layer(target_cfg: &mut Config, layer: ConfigLayer) {
    match layer {
        ConfigLayer::Raw(raw) => target_cfg.apply_raw(*raw),
        ConfigLayer::Provider(stem, provider) => {
            target_cfg.providers.insert(stem, provider);
        }
        ConfigLayer::Model(stem, model) => {
            target_cfg.models.insert(stem, model);
        }
        ConfigLayer::Profile(stem, model) => {
            target_cfg.profiles.insert(stem, model);
        }
        ConfigLayer::Hook(hook) => target_cfg.hooks.push(hook),
        ConfigLayer::Plugin(plugin) => target_cfg.plugins.push(plugin),
    }
}

fn load_package_root(
    root: &Path,
    canonical_root: PathBuf,
    target_cfg: &mut Config,
    sources: &mut Vec<PathBuf>,
) -> Result<PackageRoot, ConfigError> {
    let manifest_path = root.join("package.toml");
    let manifest_name = if path_entry_exists(&manifest_path) {
        let manifest: PackageManifest = read_toml_file(&manifest_path)?;
        manifest.name
    } else {
        None
    };

    let name = manifest_name
        .or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| root.display().to_string());

    let mut layers = Vec::new();
    let pkg_config_path = root.join("config.toml");
    if path_entry_exists(&pkg_config_path) {
        let parsed: RawConfig = read_toml_file(&pkg_config_path)?;
        reject_package_scalars(&name, &pkg_config_path, &parsed)?;
        layers.push(ConfigLayer::Raw(Box::new(parsed)));
        sources.push(pkg_config_path);
    }

    let mut themes = BTreeMap::new();
    let mut tui_presets = BTreeMap::new();
    load_root_fragments(
        root,
        Some(&name),
        &mut layers,
        sources,
        &mut themes,
        &mut tui_presets,
    )?;

    for layer in layers {
        apply_layer(target_cfg, layer);
    }

    let skills_dir = existing_dir(root.join("skills"));
    let prompts_dir = existing_dir(root.join("prompts"));
    let instructions_file = existing_file(root.join("AGENTS.md"));

    Ok(PackageRoot {
        name,
        root: root.to_path_buf(),
        canonical_root,
        skills_dir,
        prompts_dir,
        instructions_file,
        themes,
        tui_presets,
    })
}

fn load_root_fragments(
    root_dir: &Path,
    package_name: Option<&str>,
    layers: &mut Vec<ConfigLayer>,
    sources: &mut Vec<PathBuf>,
    themes: &mut BTreeMap<String, PathBuf>,
    tui_presets: &mut BTreeMap<String, PathBuf>,
) -> Result<(), ConfigError> {
    for path in list_toml_files(&root_dir.join("config.d"))? {
        let parsed: RawConfig = read_toml_file(&path)?;
        if let Some(pkg) = package_name {
            reject_package_scalars(pkg, &path, &parsed)?;
        }
        layers.push(ConfigLayer::Raw(Box::new(parsed)));
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("providers"))? {
        let provider: ProviderConfig = read_toml_file(&path)?;
        layers.push(ConfigLayer::Provider(stem, provider));
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("models"))? {
        let model: ModelConfig = read_toml_file(&path)?;
        layers.push(ConfigLayer::Model(stem, model));
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("profiles"))? {
        let profile: ProfileFile = read_toml_file(&path)?;
        layers.push(ConfigLayer::Profile(stem, profile.model));
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("hooks"))? {
        let hook: HookConfig = read_toml_file(&path)?;
        layers.push(ConfigLayer::Hook(hook));
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("plugins"))? {
        let plugin: PluginConfig = read_toml_file(&path)?;
        layers.push(ConfigLayer::Plugin(plugin));
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("themes"))? {
        themes.insert(stem, path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("tui"))? {
        tui_presets.insert(stem, path);
    }

    Ok(())
}

// Packages may contribute additive / mergeable tables (`providers`, `models`, `profiles`, `hooks`,
// `plugins`, `tui`, `statusline`, `keybindings`, `compaction`, `attachments.converters`) but must
// not hijack user-owned top-level scalars or workspace-wide policies.
fn reject_package_scalars(package: &str, path: &Path, cfg: &RawConfig) -> Result<(), ConfigError> {
    let disallowed: [(&'static str, bool); 6] = [
        ("default_model", cfg.default_model.is_some()),
        ("theme", cfg.theme.is_some()),
        ("memory", cfg.memory.is_some()),
        (
            "attachments.policy",
            cfg.attachments
                .as_ref()
                .is_some_and(|attachments| attachments.policy.is_some()),
        ),
        (
            "attachments.max_bytes",
            cfg.attachments
                .as_ref()
                .is_some_and(|attachments| attachments.max_bytes.is_some()),
        ),
        ("package_roots", !cfg.package_roots.is_empty()),
    ];

    if let Some((field, _)) = disallowed.into_iter().find(|&(_, present)| present) {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field,
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn read_toml_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, ConfigError> {
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&raw).map_err(|source| ConfigError::ParseFile {
        path: path.to_path_buf(),
        source,
    })
}

fn list_toml_files(dir: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::ReadDir {
                path: dir.to_path_buf(),
                source,
            });
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ConfigError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let is_toml = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        if name.starts_with('.') || !is_toml {
            continue;
        }
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => files.push(path),
            Err(source)
                if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) =>
            {
                return Err(ConfigError::ReadFile { path, source });
            }
            Ok(_) | Err(_) => {}
        }
    }
    files.sort();
    Ok(files)
}

fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn list_named_toml_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, ConfigError> {
    let mut named = Vec::new();
    for path in list_toml_files(dir)? {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            named.push((stem.to_owned(), path));
        }
    }
    Ok(named)
}

fn existing_dir(path: PathBuf) -> Option<PathBuf> {
    path.is_dir().then_some(path)
}

fn existing_file(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests;
