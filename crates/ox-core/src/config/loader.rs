//! Layered configuration directory and declarative package root loading.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ox_sys::xdg;
use serde::{Deserialize, Serialize};

use super::{
    AgentProfile, Config, ConfigError, deep_merge_table, format_toml_parse_error,
    parse_profile_file,
};
use crate::prompt::AGENTS_FILENAME;

/// Manifest filename searched inside each package root directory.
pub const PACKAGE_MANIFEST_FILENAME: &str = "package.toml";

/// Optional `package.toml` manifest inside a package root directory.
///
/// Unknown fields are ignored for forward compatibility with newer package metadata.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// Optional human-readable package name, defaulting to the root directory name.
    pub name: Option<String>,
    /// Optional semantic version string (for example `"0.2.0-rc.1"`).
    pub version: Option<String>,
    /// Optional short summary of the package.
    pub description: Option<String>,
    /// Optional SPDX license identifier.
    pub license: Option<String>,
    /// Optional list of package authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// Optional homepage URL.
    pub homepage: Option<String>,
    /// Optional source repository URL.
    pub repository: Option<String>,
    /// Optional minimum `ox` semantic version required by this package.
    pub min_ox_version: Option<String>,
}

/// Result of comparing a package's `min_ox_version` against the running `ox` version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionCompatibility {
    /// No `min_ox_version` was declared, or the running version satisfies it.
    Compatible,
    /// Running version is lower than the declared `min_ox_version`.
    TooOld {
        /// Minimum version required by the package.
        required: String,
        /// Running `ox` version.
        current: String,
    },
    /// The declared `min_ox_version` could not be parsed as a semantic version.
    InvalidRequirement(String),
}

impl PackageManifest {
    /// Checks whether `current_version` satisfies [`Self::min_ox_version`].
    #[must_use]
    pub fn check_min_ox_version(&self, current_version: &str) -> VersionCompatibility {
        let Some(raw_required) = self
            .min_ox_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return VersionCompatibility::Compatible;
        };

        let Some(required) = SemVer::parse(raw_required) else {
            return VersionCompatibility::InvalidRequirement(raw_required.to_owned());
        };
        let Some(current) = SemVer::parse(current_version.trim()) else {
            return VersionCompatibility::Compatible;
        };

        if current < required {
            VersionCompatibility::TooOld {
                required: raw_required.to_owned(),
                current: current_version.trim().to_owned(),
            }
        } else {
            VersionCompatibility::Compatible
        }
    }
}

/// How a [`PackageRoot`] was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageOrigin {
    /// Auto-discovered from a bundled package search directory (`packages/*`).
    Bundled,
    /// Explicitly listed in user configuration `package_roots`.
    Explicit,
}

/// Discovered declarative package root and its standard resource locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRoot {
    /// Package name from `package.toml` or the root directory name.
    pub name: String,
    /// Parsed `package.toml` manifest metadata (default when no manifest file is present).
    pub manifest: PackageManifest,
    /// Whether this package was auto-discovered as a bundled package or explicitly declared.
    pub origin: PackageOrigin,
    /// Configured or discovered path to the package root.
    pub root: PathBuf,
    /// Canonicalized path used for symlink-safe deduplication.
    pub canonical_root: PathBuf,
    /// Theme files discovered under `themes/<name>.toml`, keyed by file stem.
    pub themes: BTreeMap<String, PathBuf>,
    /// TUI preset files discovered under `tui/<name>.toml`, keyed by file stem.
    pub tui_presets: BTreeMap<String, PathBuf>,
    /// Optional `skills/` directory inside the package root.
    pub skills_dir: Option<PathBuf>,
    /// Optional `prompts/` directory inside the package root.
    pub prompts_dir: Option<PathBuf>,
    /// Optional `AGENTS.md` instructions file inside the package root.
    pub instructions_file: Option<PathBuf>,
}

/// Result of loading a layered configuration root and any declared or bundled package roots.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LoadedConfig {
    /// Final merged configuration.
    pub config: Config,
    /// Ordered list of loaded configuration and profile files (lowest to highest precedence).
    pub sources: Vec<PathBuf>,
    /// Discovered package roots in lowest-to-highest precedence order, deduplicated by canonical
    /// path.
    pub package_roots: Vec<PackageRoot>,
    /// Whether the user configuration root itself contributed any config files, explicit
    /// `package_roots`, themes, or TUI presets.
    pub has_user_config: bool,
    /// Discovered `themes/<name>.toml` files across package roots and the config root.
    pub themes: BTreeMap<String, PathBuf>,
    /// Discovered `tui/<name>.toml` preset files across package roots and the config root.
    pub tui_presets: BTreeMap<String, PathBuf>,
    /// Optional `skills/` directory inside the user configuration root.
    pub skills_dir: Option<PathBuf>,
    /// Optional `prompts/` directory inside the user configuration root.
    pub prompts_dir: Option<PathBuf>,
    /// Optional `AGENTS.md` instructions file inside the user configuration root.
    pub instructions_file: Option<PathBuf>,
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

    /// Returns all discovered `skills/` directories from package roots (bundled and explicit) in
    /// lowest-to-highest precedence order, deduplicated by canonical path.
    #[must_use]
    pub fn package_skill_dirs(&self) -> Vec<PathBuf> {
        dedup_canonical_paths(
            self.package_roots
                .iter()
                .filter_map(|pkg| pkg.skills_dir.clone()),
        )
    }

    /// Returns all discovered `skills/` directories from package roots and the config root in
    /// lowest-to-highest precedence order, deduplicated by canonical path.
    #[must_use]
    pub fn skill_dirs(&self) -> Vec<PathBuf> {
        dedup_canonical_paths(
            self.package_roots
                .iter()
                .filter_map(|pkg| pkg.skills_dir.clone())
                .chain(self.skills_dir.clone()),
        )
    }

    /// Returns all discovered `prompts/` directories from package roots and the config root in
    /// lowest-to-highest precedence order, deduplicated by canonical path.
    #[must_use]
    pub fn prompt_dirs(&self) -> Vec<PathBuf> {
        dedup_canonical_paths(
            self.package_roots
                .iter()
                .filter_map(|pkg| pkg.prompts_dir.clone())
                .chain(self.prompts_dir.clone()),
        )
    }

    /// Returns all discovered `AGENTS.md` files from package roots and the config root in
    /// lowest-to-highest precedence order, deduplicated by canonical path.
    #[must_use]
    pub fn instruction_files(&self) -> Vec<PathBuf> {
        dedup_canonical_paths(
            self.package_roots
                .iter()
                .filter_map(|pkg| pkg.instructions_file.clone())
                .chain(self.instructions_file.clone()),
        )
    }
}

/// Discovers bundled native resource package directories using the current process executable
/// directory and XDG data environment variables.
#[must_use]
pub fn default_bundled_package_dirs() -> Vec<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let data_dirs = xdg::data_dirs();
    let data_home = xdg::data_home();
    discover_bundled_package_dirs(exe_dir.as_deref(), &data_dirs, data_home.as_deref())
}

/// Discovers bundled native resource package directories (subdirectories containing
/// `package.toml`) across the standard search locations in lowest-to-highest precedence order,
/// deduplicated by canonical path and package directory name (higher-precedence layers replace
/// lower-precedence packages with the same directory name):
///
/// 1. `<exe-dir>/packages/*`
/// 2. `<exe-dir>/../share/ox/packages/*`
/// 3. `$XDG_DATA_DIRS/ox/packages/*` (entries reversed so earlier XDG directories win)
/// 4. `$XDG_DATA_HOME/ox/packages/*`
#[must_use]
pub fn discover_bundled_package_dirs(
    exe_dir: Option<&Path>,
    data_dirs: &[PathBuf],
    data_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut search_roots = Vec::new();
    if let Some(dir) = exe_dir {
        search_roots.push(dir.join("packages"));
        if let Some(prefix) = dir.parent() {
            search_roots.push(prefix.join("share").join("ox").join("packages"));
        }
    }
    for dir in data_dirs.iter().rev() {
        search_roots.push(dir.join("ox").join("packages"));
    }
    if let Some(dir) = data_home {
        search_roots.push(dir.join("ox").join("packages"));
    }

    let mut discovered: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let mut seen_canonical = BTreeSet::new();

    for packages_dir in search_roots {
        let entries = match fs::read_dir(&packages_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(
                    path = %packages_dir.display(),
                    error = %err,
                    "failed to read bundled packages directory"
                );
                continue;
            }
        };

        let mut candidates = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(
                        path = %packages_dir.display(),
                        error = %err,
                        "failed to read entry in bundled packages directory"
                    );
                    continue;
                }
            };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if fs::metadata(&path).is_ok_and(|meta| meta.is_dir())
                && path.join(PACKAGE_MANIFEST_FILENAME).is_file()
            {
                candidates.push((name.to_owned(), path));
            }
        }
        candidates.sort_by(|a, b| a.1.cmp(&b.1));

        for (dir_name, pkg_dir) in candidates {
            let canonical = match fs::canonicalize(&pkg_dir) {
                Ok(canonical) => canonical,
                Err(err) => {
                    tracing::warn!(
                        path = %pkg_dir.display(),
                        error = %err,
                        "failed to canonicalize bundled package directory"
                    );
                    continue;
                }
            };
            if seen_canonical.insert(canonical.clone()) {
                discovered.retain(|(existing, _, existing_canonical)| {
                    if existing == &dir_name {
                        _ = seen_canonical.remove(existing_canonical);
                        false
                    } else {
                        true
                    }
                });
                discovered.push((dir_name, pkg_dir, canonical));
            }
        }
    }

    discovered.into_iter().map(|(_, path, _)| path).collect()
}

pub(super) fn load_from_file(
    path: &Path,
    bundled_packages: &[PathBuf],
) -> Result<LoadedConfig, ConfigError> {
    let root_dir = path.parent().unwrap_or_else(|| Path::new("."));
    load_layered_root(root_dir, Some(path), bundled_packages)
}

pub(super) fn load_from_dir(
    root: &Path,
    bundled_packages: &[PathBuf],
) -> Result<LoadedConfig, ConfigError> {
    let default_file = root.join("config.toml");
    let explicit = path_entry_exists(&default_file).then_some(default_file);
    load_layered_root(root, explicit.as_deref(), bundled_packages)
}

#[derive(Default)]
struct ConfigAccumulator {
    table: toml::Table,
    sources: Vec<PathBuf>,
    themes: BTreeMap<String, PathBuf>,
    tui_presets: BTreeMap<String, PathBuf>,
    package_roots: Vec<PackageRoot>,
    seen_canonical: BTreeSet<PathBuf>,
}

impl ConfigAccumulator {
    fn load_bundled_packages(
        &mut self,
        bundled_packages: &[PathBuf],
        skip_canonical: &BTreeSet<PathBuf>,
    ) -> Result<(), ConfigError> {
        for pkg_path in bundled_packages {
            let canonical = match fs::canonicalize(pkg_path) {
                Ok(canonical) => canonical,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(ConfigError::ReadDir {
                        path: pkg_path.clone(),
                        source,
                    });
                }
            };
            if skip_canonical.contains(&canonical) || !self.seen_canonical.insert(canonical.clone())
            {
                continue;
            }
            self.load_package(pkg_path, canonical, PackageOrigin::Bundled)?;
        }
        Ok(())
    }

    fn load_package(
        &mut self,
        root: &Path,
        canonical_root: PathBuf,
        origin: PackageOrigin,
    ) -> Result<(), ConfigError> {
        let pkg = load_package_root(
            root,
            canonical_root,
            origin,
            &mut self.table,
            &mut self.sources,
        )?;
        self.themes.extend(pkg.themes.clone());
        self.tui_presets.extend(pkg.tui_presets.clone());
        self.package_roots.push(pkg);
        Ok(())
    }

    fn into_loaded(
        self,
        has_user_config: bool,
        skills_dir: Option<PathBuf>,
        prompts_dir: Option<PathBuf>,
        instructions_file: Option<PathBuf>,
    ) -> Result<LoadedConfig, ConfigError> {
        let config: Config = toml::Value::Table(self.table)
            .try_into()
            .map_err(|err| ConfigError::Toml(format_toml_parse_error(None, &err)))?;
        Ok(LoadedConfig {
            config,
            sources: self.sources,
            package_roots: self.package_roots,
            has_user_config,
            themes: self.themes,
            tui_presets: self.tui_presets,
            skills_dir,
            prompts_dir,
            instructions_file,
        })
    }
}

pub(super) fn load_bundled_only(bundled_packages: &[PathBuf]) -> Result<LoadedConfig, ConfigError> {
    let mut acc = ConfigAccumulator::default();
    acc.load_bundled_packages(bundled_packages, &BTreeSet::new())?;
    acc.into_loaded(false, None, None, None)
}

fn load_layered_root(
    root_dir: &Path,
    config_file: Option<&Path>,
    bundled_packages: &[PathBuf],
) -> Result<LoadedConfig, ConfigError> {
    let mut user_table = toml::Table::new();
    let mut user_sources = Vec::new();
    let mut user_themes = BTreeMap::new();
    let mut user_tui_presets = BTreeMap::new();

    if let Some(path) = config_file {
        let parsed: toml::Table = read_toml_file(path)?;
        merge_config_table(&mut user_table, parsed);
        user_sources.push(path.to_path_buf());
    }

    load_root_fragments(
        root_dir,
        None,
        &mut user_table,
        &mut user_sources,
        &mut user_themes,
        &mut user_tui_presets,
    )?;

    let user_package_roots = extract_package_roots(&user_table);
    let has_user_config = !user_sources.is_empty()
        || !user_package_roots.is_empty()
        || !user_themes.is_empty()
        || !user_tui_presets.is_empty();

    let mut resolved_explicit = Vec::with_capacity(user_package_roots.len());
    let mut explicit_canonical = BTreeSet::new();
    for raw_pkg_path in &user_package_roots {
        let resolved = root_dir.join(raw_pkg_path);
        let canonical = fs::canonicalize(&resolved).map_err(|source| ConfigError::ReadDir {
            path: resolved.clone(),
            source,
        })?;
        explicit_canonical.insert(canonical.clone());
        resolved_explicit.push((resolved, canonical));
    }

    let mut acc = ConfigAccumulator::default();
    acc.load_bundled_packages(bundled_packages, &explicit_canonical)?;

    for (resolved, canonical) in resolved_explicit {
        if !acc.seen_canonical.insert(canonical.clone()) {
            continue;
        }
        acc.load_package(&resolved, canonical, PackageOrigin::Explicit)?;
    }

    merge_config_table(&mut acc.table, user_table);
    acc.sources.extend(user_sources);
    acc.themes.extend(user_themes);
    acc.tui_presets.extend(user_tui_presets);

    let skills_dir = existing_dir(root_dir.join("skills"));
    let prompts_dir = existing_dir(root_dir.join("prompts"));
    let instructions_file = existing_file(root_dir.join(AGENTS_FILENAME));
    acc.into_loaded(has_user_config, skills_dir, prompts_dir, instructions_file)
}

fn load_package_root(
    root: &Path,
    canonical_root: PathBuf,
    origin: PackageOrigin,
    target_table: &mut toml::Table,
    sources: &mut Vec<PathBuf>,
) -> Result<PackageRoot, ConfigError> {
    let manifest_path = root.join(PACKAGE_MANIFEST_FILENAME);
    let manifest: PackageManifest = if path_entry_exists(&manifest_path) {
        read_toml_file(&manifest_path)?
    } else {
        PackageManifest::default()
    };

    let name = manifest
        .name
        .clone()
        .or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| root.display().to_string());

    match manifest.check_min_ox_version(env!("CARGO_PKG_VERSION")) {
        VersionCompatibility::Compatible => {}
        VersionCompatibility::TooOld { required, current } => {
            tracing::warn!(
                package = %name,
                path = %root.display(),
                required = %required,
                current = %current,
                "package requires a newer version of ox"
            );
        }
        VersionCompatibility::InvalidRequirement(raw) => {
            tracing::warn!(
                package = %name,
                path = %root.display(),
                min_ox_version = %raw,
                "package declares an invalid min_ox_version"
            );
        }
    }

    let pkg_config_path = root.join("config.toml");
    if path_entry_exists(&pkg_config_path) {
        let parsed: toml::Table = read_toml_file(&pkg_config_path)?;
        reject_package_scalars(&name, &pkg_config_path, &parsed)?;
        merge_config_table(target_table, parsed);
        sources.push(pkg_config_path);
    }

    let mut themes = BTreeMap::new();
    let mut tui_presets = BTreeMap::new();
    load_root_fragments(
        root,
        Some(&name),
        target_table,
        sources,
        &mut themes,
        &mut tui_presets,
    )?;

    let skills_dir = existing_dir(root.join("skills"));
    let prompts_dir = existing_dir(root.join("prompts"));
    let instructions_file = existing_file(root.join(AGENTS_FILENAME));

    Ok(PackageRoot {
        name,
        manifest,
        origin,
        root: root.to_path_buf(),
        canonical_root,
        themes,
        tui_presets,
        skills_dir,
        prompts_dir,
        instructions_file,
    })
}

fn load_root_fragments(
    root_dir: &Path,
    package_name: Option<&str>,
    target: &mut toml::Table,
    sources: &mut Vec<PathBuf>,
    themes: &mut BTreeMap<String, PathBuf>,
    tui_presets: &mut BTreeMap<String, PathBuf>,
) -> Result<(), ConfigError> {
    for path in list_toml_files(&root_dir.join("config.d"))? {
        let parsed: toml::Table = read_toml_file(&path)?;
        if let Some(pkg) = package_name {
            reject_package_scalars(pkg, &path, &parsed)?;
        }
        merge_config_table(target, parsed);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("providers"))? {
        let provider: toml::Table = read_toml_file(&path)?;
        insert_named_entry(target, "providers", stem, toml::Value::Table(provider));
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("models"))? {
        let model: toml::Table = read_toml_file(&path)?;
        insert_named_entry(target, "models", stem, toml::Value::Table(model));
        sources.push(path);
    }

    let profiles_dir = root_dir.join("profiles");
    for (stem, path) in list_named_toml_files(&profiles_dir)? {
        let profile: AgentProfile = read_toml_file(&path)?;
        let value = toml::Value::try_from(&profile)
            .expect("AgentProfile serializes cleanly to a TOML value");
        insert_named_entry(target, "profiles", stem, value);
        sources.push(path);
    }

    for path in list_files_with_ext(&profiles_dir, "md")? {
        let (name, profile) = parse_profile_file(&path)?;
        let value = toml::Value::try_from(&profile)
            .expect("AgentProfile serializes cleanly to a TOML value");
        insert_named_entry(target, "profiles", name, value);
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("hooks"))? {
        let hook: toml::Table = read_toml_file(&path)?;
        push_array_entry(target, "hooks", toml::Value::Table(hook));
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("plugins"))? {
        let plugin: toml::Table = read_toml_file(&path)?;
        push_array_entry(target, "plugins", toml::Value::Table(plugin));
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

fn merge_config_table(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match key.as_str() {
            "providers" | "models" | "profiles" => match (base.get_mut(&key), value) {
                (Some(toml::Value::Table(base_map)), toml::Value::Table(overlay_map)) => {
                    base_map.extend(overlay_map);
                }
                (_, value) => {
                    base.insert(key, value);
                }
            },
            "default_model" | "session_mode" | "theme" => {
                if value.as_str().is_some_and(|s| s.trim().is_empty()) {
                    continue;
                }
                base.insert(key, value);
            }
            "package_roots" => match (base.get_mut(&key), value) {
                (Some(toml::Value::Array(base_items)), toml::Value::Array(overlay_items)) => {
                    for item in overlay_items {
                        if !base_items.contains(&item) {
                            base_items.push(item);
                        }
                    }
                }
                (_, value) => {
                    base.insert(key, value);
                }
            },
            "hooks" | "plugins" => match (base.get_mut(&key), value) {
                (Some(toml::Value::Array(base_items)), toml::Value::Array(overlay_items)) => {
                    base_items.extend(overlay_items);
                }
                (_, value) => {
                    base.insert(key, value);
                }
            },
            _ => match (base.get_mut(&key), value) {
                (Some(toml::Value::Table(base_table)), toml::Value::Table(overlay_table)) => {
                    deep_merge_table(base_table, overlay_table);
                }
                (_, value) => {
                    base.insert(key, value);
                }
            },
        }
    }
}

fn insert_named_entry(target: &mut toml::Table, section: &str, key: String, value: toml::Value) {
    let entry = target
        .entry(section.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let toml::Value::Table(map) = entry {
        map.insert(key, value);
    } else {
        let mut map = toml::Table::new();
        map.insert(key, value);
        *entry = toml::Value::Table(map);
    }
}

fn push_array_entry(target: &mut toml::Table, section: &str, value: toml::Value) {
    let entry = target
        .entry(section.to_owned())
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    if let toml::Value::Array(items) = entry {
        items.push(value);
    } else {
        *entry = toml::Value::Array(vec![value]);
    }
}

fn extract_package_roots(table: &toml::Table) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Some(items) = table.get("package_roots").and_then(toml::Value::as_array) else {
        return roots;
    };
    for item in items {
        if let Some(raw) = item.as_str() {
            let path = PathBuf::from(raw);
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
    }
    roots
}

// Packages may contribute additive / mergeable tables, but must not hijack user-owned top-level
// scalars or workspace policies.
fn reject_package_scalars(
    package: &str,
    path: &Path,
    table: &toml::Table,
) -> Result<(), ConfigError> {
    let attachments = table.get("attachments").and_then(toml::Value::as_table);
    let disallowed: &[(&'static str, bool)] = &[
        ("default_model", table.contains_key("default_model")),
        ("max_stop_blocks", table.contains_key("max_stop_blocks")),
        (
            "max_parallel_tool_calls",
            table.contains_key("max_parallel_tool_calls"),
        ),
        ("session_mode", table.contains_key("session_mode")),
        ("theme", table.contains_key("theme")),
        (
            "attachments.policy",
            attachments.is_some_and(|a| a.contains_key("policy")),
        ),
        (
            "attachments.max_bytes",
            attachments.is_some_and(|a| a.contains_key("max_bytes")),
        ),
        (
            "package_roots",
            table
                .get("package_roots")
                .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty)),
        ),
        ("sandbox", table.contains_key("sandbox")),
        ("acp", table.contains_key("acp")),
        ("daemon", table.contains_key("daemon")),
    ];

    if let Some(&(field, _)) = disallowed.iter().find(|&&(_, present)| present) {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field,
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn read_toml_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, ConfigError> {
    let raw = crate::read_regular_to_string(path).map_err(|source| ConfigError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&raw).map_err(|err| ConfigError::ParseFile {
        path: path.to_path_buf(),
        message: format_toml_parse_error(Some(&raw), &err),
    })
}

fn list_toml_files(dir: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    list_files_with_ext(dir, "toml")
}

fn list_files_with_ext(dir: &Path, expected_ext: &str) -> Result<Vec<PathBuf>, ConfigError> {
    list_regular_files_with_extensions(
        dir,
        &[expected_ext],
        |path, source| {
            Err(ConfigError::ReadDir {
                path: path.to_path_buf(),
                source,
            })
        },
        |path, source| {
            Err(ConfigError::ReadFile {
                path: path.to_path_buf(),
                source,
            })
        },
    )
}

/// Lists non-hidden regular files (following symlinks) inside `dir` whose extension matches one of
/// `extensions` case-insensitively, sorted by filename.
pub(super) fn list_regular_files_with_extensions<E>(
    dir: &Path,
    extensions: &[&str],
    mut on_dir_err: impl FnMut(&Path, std::io::Error) -> Result<(), E>,
    mut on_file_err: impl FnMut(&Path, std::io::Error) -> Result<(), E>,
) -> Result<Vec<PathBuf>, E> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            on_dir_err(dir, err)?;
            return Ok(Vec::new());
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                on_dir_err(dir, err)?;
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let has_ext = path.extension().is_some_and(|ext| {
            extensions
                .iter()
                .any(|expected| ext.eq_ignore_ascii_case(expected))
        });
        if name.starts_with('.') || !has_ext {
            continue;
        }
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => files.push(path),
            Ok(_) => {}
            Err(err) => on_file_err(&path, err)?,
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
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

fn dedup_canonical_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::new();
    for path in paths {
        let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            deduped.push(path);
        }
    }
    deduped
}

#[derive(Debug, PartialEq, Eq)]
enum PreReleaseIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreReleaseIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreReleaseIdent>,
}

impl SemVer {
    fn parse(input: &str) -> Option<Self> {
        let without_build = match input.split_once('+') {
            Some((before_build, build)) => {
                if !is_valid_build_metadata(build) {
                    return None;
                }
                before_build
            }
            None => input,
        };
        let (core, pre_str) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_numeric_ident(parts.next()?)?;
        let minor = parse_numeric_ident(parts.next()?)?;
        let patch = parse_numeric_ident(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        let mut pre = Vec::new();
        if let Some(raw_pre) = pre_str {
            if raw_pre.is_empty() {
                return None;
            }
            for ident in raw_pre.split('.') {
                if ident.is_empty() || !ident.bytes().all(is_semver_ident_char) {
                    return None;
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreReleaseIdent::Numeric(parse_numeric_ident(ident)?));
                } else {
                    pre.push(PreReleaseIdent::AlphaNumeric(ident.to_owned()));
                }
            }
        }

        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

fn is_semver_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

fn parse_numeric_ident(ident: &str) -> Option<u64> {
    if ident.is_empty() || !ident.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if ident.len() > 1 && ident.starts_with('0') {
        return None;
    }
    ident.parse::<u64>().ok()
}

fn is_valid_build_metadata(build: &str) -> bool {
    !build.is_empty()
        && build
            .split('.')
            .all(|ident| !ident.is_empty() && ident.bytes().all(is_semver_ident_char))
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests;
