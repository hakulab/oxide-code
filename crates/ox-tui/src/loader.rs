//! Shared TOML inheritance and cycle-detection loader for themes and TUI presets.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::de::DeserializeOwned;

/// Parent reference resolved from a deserialized TOML spec.
pub(crate) enum ParentRef<'a> {
    /// Inherit from a built-in name or a relative / absolute file path.
    Inherits(&'a str),
    /// Inherit only from a built-in name.
    BuiltinOnly(&'a str),
    /// Use the loader's default base without an explicit parent.
    None,
}

/// Strategy trait for TOML documents that support single-parent inheritance.
pub(crate) trait InheritedToml {
    /// Raw TOML specification type.
    type Spec: DeserializeOwned;
    /// Resolved output value.
    type Output;
    /// Human-readable kind name used in error messages (for example `"theme"` or `"TUI preset"`).
    const KIND: &'static str;

    /// Extracts and validates the optional parent reference from `spec`.
    fn parent_ref(spec: &Self::Spec) -> Result<ParentRef<'_>>;

    /// Looks up a built-in value by name.
    fn load_builtin(name: &str) -> Option<Self::Output>;

    /// Returns the default base value when no parent is specified.
    fn default_base() -> Self::Output;

    /// Applies `spec` on top of `base`.
    fn apply(base: Self::Output, spec: Self::Spec) -> Result<Self::Output>;
}

/// Parses a TOML document using `L`, resolving any optional inheritance chain.
pub(crate) fn load_inherited_toml<L: InheritedToml>(input: &str) -> Result<L::Output> {
    let mut visited = HashSet::new();
    load_inherited_toml_with_context::<L>(input, None, &mut visited)
}

/// Loads a TOML file from disk using `L`, resolving relative / absolute parent paths with cycle
/// detection.
pub(crate) fn load_inherited_file<L: InheritedToml>(path: &Path) -> Result<L::Output> {
    let mut visited = HashSet::new();
    load_inherited_file_inner::<L>(path, &mut visited)
}

fn load_inherited_file_inner<L: InheritedToml>(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<L::Output> {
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
) -> Result<L::Output> {
    let spec: L::Spec =
        toml::from_str(input).with_context(|| format!("failed to parse {} TOML", L::KIND))?;
    let base = match L::parent_ref(&spec)? {
        ParentRef::Inherits(parent) => {
            if let Some(builtin) = L::load_builtin(parent) {
                builtin
            } else {
                let parent_path = Path::new(parent);
                let resolved = if parent_path.is_absolute() {
                    parent_path.to_path_buf()
                } else if let Some(dir) = base_dir {
                    dir.join(parent_path)
                } else {
                    parent_path.to_path_buf()
                };
                if !resolved.exists() {
                    bail!("unknown inherited {} `{parent}`", L::KIND);
                }
                load_inherited_file_inner::<L>(&resolved, visited)?
            }
        }
        ParentRef::BuiltinOnly(name) => {
            if let Some(builtin) = L::load_builtin(name) {
                builtin
            } else {
                bail!("unknown base {} `{name}`", L::KIND);
            }
        }
        ParentRef::None => L::default_base(),
    };
    L::apply(base, spec)
}
