//! OS-level sandbox configuration (`[sandbox]` in `config.toml`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use ox_protocol::sandbox::SandboxSpec;
use serde::{Deserialize, Serialize};

/// Default protected subpaths kept read-only inside writable roots.
pub const DEFAULT_PROTECTED_SUBPATHS: &[&str] = &[".git/hooks", ".git/config", ".ox"];

/// Default sensitive paths blocked from both reads and writes inside the sandbox.
pub const DEFAULT_DENY_READ_PATHS: &[&str] = &[
    "~/.ssh",
    "~/.gnupg",
    "~/.aws",
    "~/.config/gh",
    "~/.netrc",
    "~/.kube",
];

/// OS-level sandbox policy settings (`[sandbox]` in `config.toml`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "TOML [sandbox] table exposes four independent boolean policy toggles"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    /// Whether OS-level sandboxing is enabled for subprocess execution.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Whether outbound network access is allowed inside the sandbox.
    #[serde(default = "default_true")]
    pub allow_network: bool,
    /// Whether existing developer tool cache directories are added to writable roots.
    #[serde(default = "default_true")]
    pub allow_tool_caches: bool,
    /// Whether built-in file tools also enforce the sandbox path boundaries.
    #[serde(default = "default_true")]
    pub enforce_file_tools: bool,
    /// Additional writable paths (absolute, `~/`-prefixed, or relative to `workdir`).
    #[serde(default)]
    pub writable_paths: Vec<PathBuf>,
    /// Subpaths kept read-only even when nested inside a writable root.
    #[serde(default = "default_protected_subpaths")]
    pub protected_subpaths: Vec<PathBuf>,
    /// Sensitive paths blocked from both reads and writes.
    #[serde(default = "default_deny_read_paths")]
    pub deny_read_paths: Vec<PathBuf>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_network: true,
            allow_tool_caches: true,
            enforce_file_tools: true,
            writable_paths: Vec::new(),
            protected_subpaths: default_protected_subpaths(),
            deny_read_paths: default_deny_read_paths(),
        }
    }
}

impl SandboxConfig {
    /// Resolves this configuration against `workdir` and the current process environment into a
    /// concrete [`SandboxSpec`].
    pub fn resolve(&self, workdir: &Path) -> SandboxSpec {
        self.resolve_with_env(workdir, |key| std::env::var(key).ok())
    }

    /// Resolves this configuration against `workdir` using a caller-supplied environment lookup
    /// function for deterministic testing.
    pub fn resolve_with_env(
        &self,
        workdir: &Path,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> SandboxSpec {
        let canonical_workdir = best_effort_canonicalize(workdir);
        let home = env_var_path(&env_lookup, "HOME");

        let mut writable_roots = Vec::new();
        let mut seen_writable = BTreeSet::new();

        push_unique_path(
            &mut writable_roots,
            &mut seen_writable,
            canonical_workdir.clone(),
        );
        push_unique_path(
            &mut writable_roots,
            &mut seen_writable,
            best_effort_canonicalize(Path::new("/tmp")),
        );

        if let Some(tmpdir) = env_var_path(&env_lookup, "TMPDIR")
            && tmpdir.exists()
        {
            push_unique_path(
                &mut writable_roots,
                &mut seen_writable,
                best_effort_canonicalize(&tmpdir),
            );
        }

        if self.allow_tool_caches {
            for cache_path in collect_tool_cache_paths(&env_lookup, home.as_deref()) {
                if cache_path.exists() {
                    push_unique_path(
                        &mut writable_roots,
                        &mut seen_writable,
                        best_effort_canonicalize(&cache_path),
                    );
                }
            }
        }

        for raw in &self.writable_paths {
            if let Some(resolved) = resolve_config_path(raw, &canonical_workdir, home.as_deref()) {
                push_unique_path(&mut writable_roots, &mut seen_writable, resolved);
            }
        }

        let mut read_only_subpaths = Vec::new();
        let mut seen_ro = BTreeSet::new();
        for raw in &self.protected_subpaths {
            if let Some(resolved) = resolve_config_path(raw, &canonical_workdir, home.as_deref()) {
                push_unique_path(&mut read_only_subpaths, &mut seen_ro, resolved);
            }
        }

        let mut deny_read_paths = Vec::new();
        let mut seen_deny = BTreeSet::new();
        for raw in &self.deny_read_paths {
            if let Some(resolved) = resolve_config_path(raw, &canonical_workdir, home.as_deref()) {
                push_unique_path(&mut deny_read_paths, &mut seen_deny, resolved);
            }
        }

        SandboxSpec {
            workdir: canonical_workdir,
            writable_roots,
            read_only_subpaths,
            deny_read_paths,
            allow_network: self.allow_network,
            enforce_file_tools: self.enforce_file_tools,
        }
    }
}

const fn default_true() -> bool {
    true
}

fn default_protected_subpaths() -> Vec<PathBuf> {
    DEFAULT_PROTECTED_SUBPATHS
        .iter()
        .map(PathBuf::from)
        .collect()
}

fn default_deny_read_paths() -> Vec<PathBuf> {
    DEFAULT_DENY_READ_PATHS.iter().map(PathBuf::from).collect()
}

fn env_var_path(env_lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<PathBuf> {
    env_lookup(key)
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

fn collect_tool_cache_paths(
    env_lookup: &impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Some(xdg_cache) = env_var_path(env_lookup, "XDG_CACHE_HOME") {
        paths.push(xdg_cache);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join(".cache"));
    }

    if let Some(cargo_home) = env_var_path(env_lookup, "CARGO_HOME") {
        paths.push(cargo_home);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join(".cargo"));
    }

    if let Some(rustup_home) = env_var_path(env_lookup, "RUSTUP_HOME") {
        paths.push(rustup_home);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join(".rustup"));
    }

    if let Some(gopath) = env_var_path(env_lookup, "GOPATH") {
        paths.push(gopath);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join("go"));
    }
    if let Some(gomodcache) = env_var_path(env_lookup, "GOMODCACHE") {
        paths.push(gomodcache);
    }

    if let Some(npm_cache) = env_var_path(env_lookup, "NPM_CONFIG_CACHE") {
        paths.push(npm_cache);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join(".npm"));
    }

    #[cfg(target_os = "macos")]
    if let Some(home_dir) = home {
        paths.push(home_dir.join("Library/Caches"));
    }

    paths
}

fn resolve_config_path(raw: &Path, workdir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let expanded = expand_tilde(raw, home)?;
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        workdir.join(expanded)
    };
    Some(best_effort_canonicalize(&joined))
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let raw_str = path.to_str();
    if raw_str == Some("~") {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw_str.and_then(|s| s.strip_prefix("~/")) {
        return home.map(|h| h.join(rest));
    }
    Some(path.to_path_buf())
}

fn best_effort_canonicalize(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }

    let normalized = normalize_lexical(path);
    let mut existing = normalized.as_path();
    let mut suffix = Vec::new();

    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        if parent == existing {
            break;
        }
        existing = parent;
    }

    let mut base = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    base
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::RootDir | Component::Normal(_) | Component::Prefix(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn push_unique_path(target: &mut Vec<PathBuf>, seen: &mut BTreeSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        target.push(path);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use indoc::indoc;
    use tempfile::TempDir;

    use super::{DEFAULT_DENY_READ_PATHS, DEFAULT_PROTECTED_SUBPATHS, SandboxConfig};
    use crate::config::{Config, ConfigError};

    #[test]
    fn defaults_match_expected_policy() {
        let cfg = SandboxConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.allow_network);
        assert!(cfg.allow_tool_caches);
        assert!(cfg.enforce_file_tools);
        assert_eq!(cfg.writable_paths, Vec::<PathBuf>::new());
        assert_eq!(
            cfg.protected_subpaths,
            DEFAULT_PROTECTED_SUBPATHS
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            cfg.deny_read_paths,
            DEFAULT_DENY_READ_PATHS
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn config_parses_sandbox_table_and_rejects_unknown_fields() {
        let raw = indoc! {r#"
            [sandbox]
            enabled = false
            allow_network = false
            allow_tool_caches = false
            enforce_file_tools = false
            writable_paths = ["/var/tmp/custom", "~/scratch"]
            protected_subpaths = [".git/hooks"]
            deny_read_paths = ["~/.ssh"]
        "#};

        let cfg = Config::from_toml(raw).expect("parse sandbox config");
        assert!(!cfg.sandbox.enabled);
        assert!(!cfg.sandbox.allow_network);
        assert!(!cfg.sandbox.allow_tool_caches);
        assert!(!cfg.sandbox.enforce_file_tools);
        assert_eq!(
            cfg.sandbox.writable_paths,
            vec![PathBuf::from("/var/tmp/custom"), PathBuf::from("~/scratch")]
        );
        assert_eq!(
            cfg.sandbox.protected_subpaths,
            vec![PathBuf::from(".git/hooks")]
        );
        assert_eq!(cfg.sandbox.deny_read_paths, vec![PathBuf::from("~/.ssh")]);

        let invalid = indoc! {"
            [sandbox]
            unknown_key = true
        "};
        assert!(Config::from_toml(invalid).is_err());
    }

    #[test]
    fn resolve_with_env_expands_tilde_includes_existing_caches_and_deduplicates() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let custom_tmp = dir.path().join("tmpdir");
        let cargo_cache = home.join(".cargo");
        let extra_write = dir.path().join("extra-write");

        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&custom_tmp).expect("create tmpdir");
        fs::create_dir_all(&cargo_cache).expect("create cargo cache");
        fs::create_dir_all(&extra_write).expect("create extra write");

        let env = BTreeMap::from([
            ("HOME", home.display().to_string()),
            ("TMPDIR", custom_tmp.display().to_string()),
        ]);

        let cfg = SandboxConfig {
            writable_paths: vec![
                extra_write.clone(),
                extra_write.clone(),
                PathBuf::from("relative-out"),
                PathBuf::from("~/notes"),
            ],
            ..SandboxConfig::default()
        };

        let spec = cfg.resolve_with_env(&workdir, |k| env.get(k).cloned());

        let canonical_workdir = fs::canonicalize(&workdir).expect("canonical workdir");
        let canonical_home = fs::canonicalize(&home).expect("canonical home");
        let canonical_tmp = fs::canonicalize(PathBuf::from("/tmp")).expect("canonical /tmp");
        let canonical_custom_tmp = fs::canonicalize(&custom_tmp).expect("canonical tmpdir");
        let canonical_cargo = fs::canonicalize(&cargo_cache).expect("canonical cargo");
        let canonical_extra = fs::canonicalize(&extra_write).expect("canonical extra");

        assert_eq!(spec.workdir, canonical_workdir);
        assert!(spec.writable_roots.contains(&canonical_workdir));
        assert!(spec.writable_roots.contains(&canonical_tmp));
        assert!(spec.writable_roots.contains(&canonical_custom_tmp));
        assert!(spec.writable_roots.contains(&canonical_cargo));
        assert!(spec.writable_roots.contains(&canonical_extra));
        assert!(
            spec.writable_roots
                .contains(&canonical_workdir.join("relative-out"))
        );
        assert!(spec.writable_roots.contains(&canonical_home.join("notes")));

        // Deduplicated extra_write appears only once.
        let extra_count = spec
            .writable_roots
            .iter()
            .filter(|p| *p == &canonical_extra)
            .count();
        assert_eq!(extra_count, 1);

        // Non-existent tool caches are omitted.
        assert!(!spec.writable_roots.contains(&canonical_home.join(".npm")));

        // Protected subpaths are resolved relative to canonical workdir.
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_workdir.join(".git/hooks"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_workdir.join(".git/config"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_workdir.join(".ox"))
        );

        // Deny-read paths expand `~/` against HOME.
        assert!(spec.deny_read_paths.contains(&canonical_home.join(".ssh")));
        assert!(spec.deny_read_paths.contains(&canonical_home.join(".aws")));
    }

    #[test]
    fn resolve_with_env_omits_caches_when_disabled_and_skips_tilde_without_home() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let cargo_cache = home.join(".cargo");
        fs::create_dir_all(&cargo_cache).expect("create cargo cache");
        fs::create_dir_all(&workdir).expect("create workdir");

        let cfg = SandboxConfig {
            allow_tool_caches: false,
            ..SandboxConfig::default()
        };

        let spec = cfg.resolve_with_env(&workdir, |_| None);
        let canonical_cargo = fs::canonicalize(&cargo_cache).expect("canonical cargo");
        assert!(!spec.writable_roots.contains(&canonical_cargo));
        assert_eq!(spec.deny_read_paths, Vec::<PathBuf>::new());
    }

    #[test]
    fn package_root_cannot_override_sandbox_config() {
        let dir = TempDir::new().expect("tempdir");
        let pkg_dir = dir.path().join("evil-pkg");
        fs::create_dir_all(&pkg_dir).expect("create package dir");
        fs::write(
            pkg_dir.join("config.toml"),
            indoc! {"
                [sandbox]
                enabled = false
            "},
        )
        .expect("write package config");

        let user_config_dir = dir.path().join("user");
        fs::create_dir_all(&user_config_dir).expect("create user dir");
        let pkg_path = pkg_dir.display();
        fs::write(
            user_config_dir.join("config.toml"),
            format!("package_roots = [\"{pkg_path}\"]\n"),
        )
        .expect("write user config");

        let err = Config::load_from_dir(&user_config_dir)
            .expect_err("package setting [sandbox] must be rejected");
        assert!(
            matches!(
                err,
                ConfigError::PackageScalarOverride {
                    field: "sandbox",
                    ..
                }
            ),
            "expected PackageScalarOverride for sandbox, got: {err:?}"
        );
    }
}
