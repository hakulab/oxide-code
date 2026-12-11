//! Layered configuration directory and declarative package root loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Config, ConfigError, deep_merge_table};
use crate::prompt::AGENTS_FILENAME;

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
    /// Optional `agents/` directory inside the package root.
    pub agents_dir: Option<PathBuf>,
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
    /// Optional `skills/` directory inside the user configuration root.
    pub skills_dir: Option<PathBuf>,
    /// Optional `prompts/` directory inside the user configuration root.
    pub prompts_dir: Option<PathBuf>,
    /// Optional `AGENTS.md` instructions file inside the user configuration root.
    pub instructions_file: Option<PathBuf>,
    /// Optional `agents/` directory inside the active configuration root.
    pub user_agents_dir: Option<PathBuf>,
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

    /// Returns all discovered `agents/` directories from package roots in precedence order.
    #[must_use]
    pub fn agent_dirs(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.agents_dir.clone())
            .collect()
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

    let mut final_table = toml::Table::new();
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

        let pkg = load_package_root(&resolved, canonical, &mut final_table, &mut all_sources)?;
        all_themes.extend(pkg.themes.clone());
        all_tui_presets.extend(pkg.tui_presets.clone());
        discovered_packages.push(pkg);
    }

    merge_config_table(&mut final_table, user_table);
    all_sources.extend(user_sources);
    all_themes.extend(user_themes);
    all_tui_presets.extend(user_tui_presets);

    let final_cfg: Config = toml::Value::Table(final_table).try_into()?;
    let skills_dir = existing_dir(root_dir.join("skills"));
    let prompts_dir = existing_dir(root_dir.join("prompts"));
    let instructions_file = existing_file(root_dir.join(AGENTS_FILENAME));
    let user_agents_dir = existing_dir(root_dir.join("agents"));

    Ok(LoadedConfig {
        config: final_cfg,
        sources: all_sources,
        package_roots: discovered_packages,
        themes: all_themes,
        tui_presets: all_tui_presets,
        skills_dir,
        prompts_dir,
        instructions_file,
        user_agents_dir,
    })
}

fn load_package_root(
    root: &Path,
    canonical_root: PathBuf,
    target_table: &mut toml::Table,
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
    let agents_dir = existing_dir(root.join("agents"));
    let instructions_file = existing_file(root.join(AGENTS_FILENAME));

    Ok(PackageRoot {
        name,
        root: root.to_path_buf(),
        canonical_root,
        skills_dir,
        prompts_dir,
        agents_dir,
        instructions_file,
        themes,
        tui_presets,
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

    for (stem, path) in list_named_toml_files(&root_dir.join("profiles"))? {
        let profile: ProfileFile = read_toml_file(&path)?;
        insert_named_entry(target, "profiles", stem, toml::Value::String(profile.model));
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
            "default_model" | "theme" => {
                if value.as_str().is_some_and(|s| s.trim().is_empty()) {
                    continue;
                }
                base.insert(key, value);
            }
            "providers" | "models" => match (base.get_mut(&key), value) {
                (Some(toml::Value::Table(base_map)), toml::Value::Table(overlay_map)) => {
                    base_map.extend(overlay_map);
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

// Packages may contribute additive / mergeable tables (`providers`, `models`, `profiles`, `hooks`,
// `plugins`, `tui`, `statusline`, `keybindings`, `compaction`, `attachments.converters`) but must
// not hijack user-owned top-level scalars or workspace-wide policies.
fn reject_package_scalars(
    package: &str,
    path: &Path,
    table: &toml::Table,
) -> Result<(), ConfigError> {
    let attachments = table.get("attachments").and_then(toml::Value::as_table);
    let disallowed: [(&'static str, bool); 7] = [
        ("default_model", table.contains_key("default_model")),
        ("max_stop_blocks", table.contains_key("max_stop_blocks")),
        ("theme", table.contains_key("theme")),
        ("memory", table.contains_key("memory")),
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

#[cfg(test)]
mod tests;
