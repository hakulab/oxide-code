//! Shared TOML inheritance and cycle-detection loader for themes and TUI presets.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

/// Strategy trait for TOML documents that support single-parent inheritance.
pub(crate) trait InheritedToml {
    /// Human-readable kind name used in error messages (for example `"theme"` or `"TUI preset"`).
    const KIND: &'static str;

    /// Looks up a built-in TOML table by name.
    fn load_builtin(name: &str) -> Option<toml::Table>;

    /// Returns the default base TOML table when no parent is specified.
    fn default_base() -> toml::Table;

    /// Merges `overlay` on top of `base`.
    fn merge(base: &mut toml::Table, overlay: toml::Table);
}

/// Parses a TOML document using `L`, resolving any optional inheritance chain.
pub(crate) fn load_inherited_toml<L: InheritedToml>(input: &str) -> Result<toml::Table> {
    let mut visited = HashSet::new();
    load_inherited_toml_with_context::<L>(input, None, &mut visited)
}

/// Loads a TOML file from disk using `L`, resolving parent paths with cycle detection.
pub(crate) fn load_inherited_file<L: InheritedToml>(path: &Path) -> Result<toml::Table> {
    let mut visited = HashSet::new();
    load_inherited_file_inner::<L>(path, &mut visited)
}

fn load_inherited_file_inner<L: InheritedToml>(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<toml::Table> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical.clone()) {
        bail!(
            "{} inheritance cycle detected at `{}`",
            L::KIND,
            canonical.display()
        );
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read {} file `{}`", L::KIND, path.display()))?;
    let base_dir = path.parent();
    let result = load_inherited_toml_with_context::<L>(&content, base_dir, visited);
    visited.remove(&canonical);
    result
}

fn load_inherited_toml_with_context<L: InheritedToml>(
    input: &str,
    base_dir: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
) -> Result<toml::Table> {
    let mut overlay: toml::Table =
        toml::from_str(input).with_context(|| format!("failed to parse {} TOML", L::KIND))?;
    let parent_ref = match overlay.remove("inherits") {
        Some(toml::Value::String(parent)) => Some(parent),
        Some(other) => bail!(
            "failed to parse {} TOML: `inherits` must be a string, got {}",
            L::KIND,
            other.type_str()
        ),
        None => None,
    };
    let mut base = match parent_ref {
        Some(parent) => {
            if let Some(builtin) = L::load_builtin(&parent) {
                builtin
            } else {
                let parent_path = Path::new(&parent);
                let resolved =
                    base_dir.map_or_else(|| parent_path.to_path_buf(), |dir| dir.join(parent_path));
                if !resolved.exists() {
                    bail!("unknown inherited {} `{parent}`", L::KIND);
                }
                load_inherited_file_inner::<L>(&resolved, visited)?
            }
        }
        None => L::default_base(),
    };
    L::merge(&mut base, overlay);
    Ok(base)
}
