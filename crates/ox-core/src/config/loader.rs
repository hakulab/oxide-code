//! Layered configuration directory and declarative package root loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hooks::HookConfig;
use crate::memory::MemoryMode;
use crate::plugin::PluginConfig;

use super::compaction::RawCompactionConfig;
use super::{
    AttachmentPolicy, Config, ConfigError, DEFAULT_MAX_ATTACHMENT_BYTES, KeybindingsConfig,
    ModelConfig, ProviderConfig, StatusLineConfig, TuiConfigPatch,
};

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
#[derive(Debug, Default, Clone, PartialEq, Eq)]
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
    pub(super) tui: Option<TuiConfigPatch>,
    pub(super) statusline: Option<StatusLineConfig>,
    #[serde(default)]
    pub(super) keybindings: KeybindingsConfig,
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
        let statusline = (cfg.statusline != StatusLineConfig::default()).then_some(cfg.statusline);
        let tui = (!cfg.tui.is_empty()).then_some(cfg.tui);

        Self {
            providers: cfg.providers,
            models: cfg.models,
            profiles: cfg.profiles,
            default_model: cfg.default_model,
            theme: cfg.theme,
            tui,
            statusline,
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
    let mut user_cfg = Config::default();
    let mut user_sources = Vec::new();
    let mut user_themes = BTreeMap::new();
    let mut user_tui_presets = BTreeMap::new();

    if let Some(path) = config_file {
        let parsed: RawConfig = read_toml_file(path)?;
        user_cfg.apply_raw(parsed);
        user_sources.push(path.to_path_buf());
    }

    load_root_fragments(
        root_dir,
        None,
        &mut user_cfg,
        &mut user_sources,
        &mut user_themes,
        &mut user_tui_presets,
    )?;

    let mut final_cfg = Config::default();
    let mut all_sources = Vec::new();
    let mut all_themes = BTreeMap::new();
    let mut all_tui_presets = BTreeMap::new();
    let mut discovered_packages = Vec::new();
    let mut seen_canonical = BTreeSet::new();

    for raw_pkg_path in &user_cfg.package_roots {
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

    final_cfg.merge(user_cfg);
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

    let pkg_config_path = root.join("config.toml");
    if path_entry_exists(&pkg_config_path) {
        let parsed: RawConfig = read_toml_file(&pkg_config_path)?;
        reject_package_scalars(&name, &pkg_config_path, &parsed)?;
        target_cfg.apply_raw(parsed);
        sources.push(pkg_config_path);
    }

    let mut themes = BTreeMap::new();
    let mut tui_presets = BTreeMap::new();
    load_root_fragments(
        root,
        Some(&name),
        target_cfg,
        sources,
        &mut themes,
        &mut tui_presets,
    )?;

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
    target_cfg: &mut Config,
    sources: &mut Vec<PathBuf>,
    themes: &mut BTreeMap<String, PathBuf>,
    tui_presets: &mut BTreeMap<String, PathBuf>,
) -> Result<(), ConfigError> {
    for path in list_toml_files(&root_dir.join("config.d"))? {
        let parsed: RawConfig = read_toml_file(&path)?;
        if let Some(pkg) = package_name {
            reject_package_scalars(pkg, &path, &parsed)?;
        }
        target_cfg.apply_raw(parsed);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("providers"))? {
        let provider: ProviderConfig = read_toml_file(&path)?;
        target_cfg.providers.insert(stem, provider);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("models"))? {
        let model: ModelConfig = read_toml_file(&path)?;
        target_cfg.models.insert(stem, model);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("profiles"))? {
        let profile: ProfileFile = read_toml_file(&path)?;
        target_cfg.profiles.insert(stem, profile.model);
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("hooks"))? {
        let hook: HookConfig = read_toml_file(&path)?;
        target_cfg.hooks.push(hook);
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("plugins"))? {
        let plugin: PluginConfig = read_toml_file(&path)?;
        target_cfg.plugins.push(plugin);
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

fn reject_package_scalars(package: &str, path: &Path, cfg: &RawConfig) -> Result<(), ConfigError> {
    if cfg.default_model.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "default_model",
            path: path.to_path_buf(),
        });
    }
    if cfg.theme.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "theme",
            path: path.to_path_buf(),
        });
    }
    if cfg.memory.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "memory",
            path: path.to_path_buf(),
        });
    }
    if let Some(attachments) = &cfg.attachments {
        if attachments.policy.is_some() {
            return Err(ConfigError::PackageScalarOverride {
                package: package.to_owned(),
                field: "attachments.policy",
                path: path.to_path_buf(),
            });
        }
        if attachments.max_bytes.is_some() {
            return Err(ConfigError::PackageScalarOverride {
                package: package.to_owned(),
                field: "attachments.max_bytes",
                path: path.to_path_buf(),
            });
        }
    }
    if !cfg.package_roots.is_empty() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "package_roots",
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
mod tests {
    use indoc::{formatdoc, indoc};

    use super::super::ProviderWire;
    use super::*;

    #[test]
    fn load_layered_config_with_drop_ins_and_per_kind_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("config.toml"),
            indoc! {r#"
                default_model = "base-model"
                theme = "default"

                [memory]
                mode = "global"
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("config.d")).unwrap();
        fs::write(
            root.join("config.d/10-override.toml"),
            indoc! {r#"
                default_model = "fast"
                theme = "solarized"

                [memory]
                mode = "local"
                dir = ".ox/custom-memory"
            "#},
        )
        .unwrap();
        // Hidden files and non-toml files are skipped.
        fs::write(
            root.join("config.d/.hidden.toml"),
            concat!(r#"default_model = "bad""#, "\n"),
        )
        .unwrap();
        fs::write(root.join("config.d/README.md"), "not toml\n").unwrap();

        fs::create_dir_all(root.join("providers")).unwrap();
        fs::write(
            root.join("providers/corp.toml"),
            indoc! {r#"
                wire = "openai"
                base_url = "https://corp.invalid/v1"
                timeout_ms = 20000
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("models")).unwrap();
        fs::write(
            root.join("models/fast.toml"),
            indoc! {r#"
                provider = "corp"
                model = "corp-fast-1"
                max_output_tokens = 2048
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::write(
            root.join("profiles/daily.toml"),
            concat!(r#"model = "fast""#, "\n"),
        )
        .unwrap();

        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::write(
            root.join("hooks/01-gate.toml"),
            indoc! {r#"
                event = "PreToolUse"
                matcher = "bash"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("plugins")).unwrap();
        fs::write(
            root.join("plugins/01-mcp.toml"),
            indoc! {r#"
                name = "mcp"
                command = ["ox-plugin-mcp"]
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("themes")).unwrap();
        fs::write(root.join("themes/solarized.toml"), "# theme\n").unwrap();

        let loaded = Config::load_from_file(&root.join("config.toml")).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("fast"));
        assert_eq!(loaded.config.theme.as_deref(), Some("solarized"));
        assert_eq!(loaded.config.memory.mode, MemoryMode::Local);
        assert_eq!(
            loaded.config.memory.dir,
            Some(PathBuf::from(".ox/custom-memory"))
        );
        assert_eq!(loaded.config.providers["corp"].wire, ProviderWire::OpenAi);
        assert_eq!(loaded.config.models["fast"].model, "corp-fast-1");
        assert_eq!(loaded.config.resolve_profile("daily"), Some("fast"));
        assert_eq!(loaded.config.hooks.len(), 1);
        assert_eq!(loaded.config.plugins.len(), 1);
        assert_eq!(
            loaded.resolve_theme("solarized"),
            Some(root.join("themes/solarized.toml").as_path())
        );
        assert_eq!(loaded.resolve_theme("missing"), None);
        assert!(loaded.sources.len() >= 7);
    }

    #[test]
    fn load_from_dir_works_without_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("providers")).unwrap();
        fs::write(
            root.join("providers/google.toml"),
            concat!(r#"wire = "google""#, "\n"),
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.providers["google"].wire, ProviderWire::Google);
        assert_eq!(loaded.sources, vec![root.join("providers/google.toml")]);
    }

    #[test]
    fn load_package_roots_precedence_resources_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_a = dir.path().join("pkg-a");
        let pkg_b = dir.path().join("pkg-b");
        let user_root = dir.path().join("user");

        fs::create_dir_all(pkg_a.join("providers")).unwrap();
        fs::create_dir_all(pkg_a.join("skills")).unwrap();
        fs::create_dir_all(pkg_a.join("prompts")).unwrap();
        fs::create_dir_all(pkg_a.join("themes")).unwrap();
        fs::write(
            pkg_a.join("package.toml"),
            concat!(r#"name = "alpha""#, "\n"),
        )
        .unwrap();
        fs::write(
            pkg_a.join("providers/shared.toml"),
            indoc! {r#"
                wire = "google"
                timeout_ms = 1000
            "#},
        )
        .unwrap();
        fs::write(pkg_a.join("AGENTS.md"), "# Alpha instructions\n").unwrap();
        fs::write(pkg_a.join("themes/custom.toml"), "# alpha theme\n").unwrap();

        fs::create_dir_all(pkg_b.join("providers")).unwrap();
        fs::create_dir_all(pkg_b.join("themes")).unwrap();
        fs::write(
            pkg_b.join("providers/shared.toml"),
            indoc! {r#"
                wire = "anthropic"
                timeout_ms = 2000
            "#},
        )
        .unwrap();
        fs::write(pkg_b.join("themes/custom.toml"), "# beta theme\n").unwrap();

        #[cfg(unix)]
        let pkg_a_link = {
            let link = dir.path().join("pkg-a-link");
            std::os::unix::fs::symlink(&pkg_a, &link).unwrap();
            link
        };

        fs::create_dir_all(&user_root).unwrap();
        let first_pkg = pkg_a.display();
        let second_pkg = pkg_b.display();
        #[cfg(unix)]
        let packages_toml = {
            let linked_pkg = pkg_a_link.display();
            formatdoc! {r#"
                package_roots = ["{first_pkg}", "{linked_pkg}", "{second_pkg}"]
                default_model = "m1"
            "#}
        };
        #[cfg(not(unix))]
        let packages_toml = formatdoc! {r#"
            package_roots = ["{first_pkg}", "{second_pkg}"]
            default_model = "m1"
        "#};
        fs::write(user_root.join("config.toml"), packages_toml).unwrap();

        let loaded = Config::load_from_dir(&user_root).unwrap();
        assert_eq!(loaded.package_roots.len(), 2);
        assert_eq!(loaded.package_roots[0].name, "alpha");
        assert_eq!(loaded.package_roots[1].name, "pkg-b");

        // pkg_b overrides pkg_a for shared provider and theme.
        assert_eq!(
            loaded.config.providers["shared"].wire,
            ProviderWire::Anthropic
        );
        assert_eq!(loaded.config.providers["shared"].timeout_ms, Some(2000));
        assert_eq!(
            loaded.resolve_theme("custom"),
            Some(pkg_b.join("themes/custom.toml").as_path())
        );

        assert_eq!(loaded.skill_dirs(), vec![pkg_a.join("skills")]);
        assert_eq!(loaded.prompt_dirs(), vec![pkg_a.join("prompts")]);
        assert_eq!(loaded.instruction_files(), vec![pkg_a.join("AGENTS.md")]);
    }

    #[test]
    fn package_root_rejects_scalar_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("bad-pkg");
        let user_root = dir.path().join("user");
        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&user_root).unwrap();

        fs::write(
            pkg.join("config.toml"),
            concat!(r#"default_model = "hijack""#, "\n"),
        )
        .unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("package_roots = [\"{}\"]\n", pkg.display()),
        )
        .unwrap();

        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "default_model",
                ..
            }
        ));

        fs::write(
            pkg.join("config.toml"),
            concat!(r#"theme = "hijack""#, "\n"),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride { field: "theme", .. }
        ));

        fs::write(
            pkg.join("config.toml"),
            indoc! {r#"
                [memory]
                mode = "global"
            "#},
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "memory",
                ..
            }
        ));

        fs::write(
            pkg.join("config.toml"),
            concat!(r#"package_roots = ["/tmp/nested"]"#, "\n"),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "package_roots",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn load_from_read_only_directory_and_symlinked_config() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("nix-store");
        let ro_root = dir.path().join("ro-ox");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&ro_root).unwrap();

        let store_cfg = store.join("config.toml");
        fs::write(&store_cfg, concat!(r#"default_model = "ro-model""#, "\n")).unwrap();
        fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o444)).unwrap();

        let linked_cfg = ro_root.join("config.toml");
        std::os::unix::fs::symlink(&store_cfg, &linked_cfg).unwrap();
        fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o555)).unwrap();

        let loaded = Config::load_from_file(&linked_cfg).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("ro-model"));

        // Restore write bit so tempdir cleanup succeeds.
        fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn load_reports_missing_and_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let err = Config::load_from_file(&missing).unwrap_err();
        assert!(matches!(err, ConfigError::ReadFile { .. }));
        assert!(err.to_string().contains(&missing.display().to_string()));

        let bad = dir.path().join("bad.toml");
        fs::write(&bad, "default_model = [unclosed\n").unwrap();
        let err = Config::load_from_file(&bad).unwrap_err();
        assert!(matches!(err, ConfigError::ParseFile { .. }));
        assert!(err.to_string().contains(&bad.display().to_string()));
    }

    #[test]
    fn load_drop_ins_respect_lexicographical_order_and_skip_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("config.d/subdir.toml")).unwrap();
        fs::write(
            root.join("config.d/02-second.toml"),
            concat!(r#"default_model = "second""#, "\n"),
        )
        .unwrap();
        fs::write(
            root.join("config.d/01-first.toml"),
            concat!(r#"default_model = "first""#, "\n"),
        )
        .unwrap();

        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::write(
            root.join("hooks/02-second.toml"),
            indoc! {r#"
                event = "PostToolUse"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();
        fs::write(
            root.join("hooks/01-first.toml"),
            indoc! {r#"
                event = "PreToolUse"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("second"));
        assert_eq!(
            loaded.sources,
            vec![
                root.join("config.d/01-first.toml"),
                root.join("config.d/02-second.toml"),
                root.join("hooks/01-first.toml"),
                root.join("hooks/02-second.toml"),
            ]
        );
        assert_eq!(loaded.config.hooks.len(), 2);

        // Dangling symlinks in fragment directories surface ConfigError::ReadFile.
        #[cfg(unix)]
        {
            let broken = root.join("config.d/03-broken.toml");
            std::os::unix::fs::symlink(root.join("does-not-exist.toml"), &broken).unwrap();
            let err = Config::load_from_dir(root).unwrap_err();
            assert!(matches!(err, ConfigError::ReadFile { .. }));
            assert!(err.to_string().contains("03-broken.toml"));
            fs::remove_file(&broken).unwrap();
        }

        // Non-directory fragment path returns ConfigError::ReadDir.
        fs::write(root.join("providers"), "not a dir\n").unwrap();
        let err = Config::load_from_dir(root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
        assert!(err.to_string().contains("providers"));
    }

    #[test]
    fn merge_preserves_non_empty_scalars_and_allows_global_memory_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("config.toml"),
            indoc! {r#"
                default_model = "primary"
                theme = "catppuccin-mocha"

                [memory]
                mode = "local"
            "#},
        )
        .unwrap();
        fs::create_dir_all(root.join("config.d")).unwrap();
        fs::write(
            root.join("config.d/10-override.toml"),
            indoc! {r#"
                default_model = "   "
                theme = ""

                [memory]
                mode = "global"
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("primary"));
        assert_eq!(loaded.config.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(loaded.config.memory.mode, MemoryMode::Global);
    }

    #[test]
    fn load_package_roots_supports_relative_paths_and_valid_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg-rel");
        let user_root = dir.path().join("user");
        fs::create_dir_all(pkg.join("config.d")).unwrap();
        fs::create_dir_all(&user_root).unwrap();

        fs::write(
            pkg.join("config.toml"),
            indoc! {r#"
                [providers.rel]
                wire = "openai"
            "#},
        )
        .unwrap();
        fs::write(
            user_root.join("config.toml"),
            concat!(r#"package_roots = ["../pkg-rel"]"#, "\n"),
        )
        .unwrap();

        let loaded = Config::load_from_dir(&user_root).unwrap();
        assert_eq!(loaded.package_roots.len(), 1);
        assert_eq!(loaded.config.providers["rel"].wire, ProviderWire::OpenAi);
        assert!(
            loaded
                .sources
                .iter()
                .any(|p| p.ends_with("pkg-rel/config.toml"))
        );

        // Package config.d drop-ins must also reject top-level scalars.
        let bad_drop_in = pkg.join("config.d/01-bad.toml");
        fs::write(&bad_drop_in, concat!(r#"theme = "hijack""#, "\n")).unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride { field: "theme", .. }
        ));
        assert!(err.to_string().contains("01-bad.toml"));
    }

    #[cfg(unix)]
    #[test]
    fn load_package_roots_reports_broken_and_cyclic_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let user_root = dir.path().join("user");
        fs::create_dir_all(&user_root).unwrap();

        let broken = dir.path().join("broken-pkg");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &broken).unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("package_roots = [\"{}\"]\n", broken.display()),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
        assert!(err.to_string().contains(&broken.display().to_string()));

        let loop_a = dir.path().join("loop-a");
        let loop_b = dir.path().join("loop-b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("package_roots = [\"{}\"]\n", loop_a.display()),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
    }

    #[test]
    fn tui_preset_discovery_in_config_root_and_package_roots_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_a = dir.path().join("pkg-a");
        let pkg_b = dir.path().join("pkg-b");
        let user_root = dir.path().join("user");

        fs::create_dir_all(pkg_a.join("tui")).unwrap();
        fs::create_dir_all(pkg_b.join("tui")).unwrap();
        fs::create_dir_all(user_root.join("tui")).unwrap();

        fs::write(pkg_a.join("tui/only-a.toml"), "# pkg-a preset\n").unwrap();
        fs::write(pkg_a.join("tui/shared.toml"), "# pkg-a shared\n").unwrap();
        fs::write(pkg_b.join("tui/shared.toml"), "# pkg-b shared\n").unwrap();
        fs::write(pkg_b.join("tui/override-me.toml"), "# pkg-b override\n").unwrap();
        fs::write(user_root.join("tui/override-me.toml"), "# user override\n").unwrap();
        fs::write(user_root.join("tui/user-only.toml"), "# user only\n").unwrap();

        let first_pkg = pkg_a.display();
        let second_pkg = pkg_b.display();
        fs::write(
            user_root.join("config.toml"),
            formatdoc! {r#"
                package_roots = ["{first_pkg}", "{second_pkg}"]
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(&user_root).unwrap();

        let expected = [
            ("only-a", Some(pkg_a.join("tui/only-a.toml"))),
            ("shared", Some(pkg_b.join("tui/shared.toml"))),
            ("override-me", Some(user_root.join("tui/override-me.toml"))),
            ("user-only", Some(user_root.join("tui/user-only.toml"))),
            ("missing", None),
        ];
        for (stem, expected_path) in expected {
            assert_eq!(
                loaded.resolve_tui_preset(stem),
                expected_path.as_deref(),
                "stem `{stem}`"
            );
        }
    }

    #[test]
    fn load_plugins_parses_opaque_config_and_defaults_omitted_to_null() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("plugins")).unwrap();

        fs::write(
            root.join("config.toml"),
            indoc! {r#"
                [[plugins]]
                name = "inline-configured"
                command = ["ox-plugin-inline"]

                [plugins.config]
                endpoint = "https://example.com/api"
                retries = 3
                tags = ["alpha", "beta"]

                [[plugins]]
                name = "inline-bare"
                command = ["ox-plugin-bare"]
            "#},
        )
        .unwrap();
        fs::write(
            root.join("plugins/fragment.toml"),
            indoc! {r#"
                name = "fragment-configured"
                command = ["ox-plugin-fragment"]

                [config]
                enabled = true
                nested = { mode = "strict" }
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();

        assert_eq!(loaded.config.plugins.len(), 3);
        assert_eq!(loaded.config.plugins[0].name, "inline-configured");
        assert_eq!(
            loaded.config.plugins[0].config,
            serde_json::json!({
                "endpoint": "https://example.com/api",
                "retries": 3,
                "tags": ["alpha", "beta"],
            })
        );
        assert_eq!(loaded.config.plugins[1].name, "inline-bare");
        assert_eq!(loaded.config.plugins[1].config, serde_json::Value::Null);
        assert_eq!(loaded.config.plugins[2].name, "fragment-configured");
        assert_eq!(
            loaded.config.plugins[2].config,
            serde_json::json!({
                "enabled": true,
                "nested": { "mode": "strict" },
            })
        );
    }
}
