//! OS-level sandbox configuration (`[sandbox]` in `config.toml`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use ox_protocol::sandbox::LinuxSandboxBackend;
use ox_protocol::sandbox::SandboxSpec;
use ox_sys::fs::{canonicalize_best_effort, expand_tilde};
use ox_sys::xdg::{cache_home_from, config_home_from, data_home_from, state_home_from};
use serde::{Deserialize, Serialize};

const BUILTIN_SANDBOX_TOML: &str = include_str!("../../config/sandbox.toml");

static BUILTIN_SANDBOX_DEFAULTS: OnceLock<SandboxConfig> = OnceLock::new();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuiltinSandboxFile {
    sandbox: BuiltinSandboxDefaults,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "TOML [sandbox] table exposes independent boolean policy toggles"
)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuiltinSandboxDefaults {
    enabled: bool,
    allow_network: bool,
    allow_tool_caches: bool,
    enforce_file_tools: bool,
    linux_backend: LinuxSandboxBackend,
    writable_paths: Vec<PathBuf>,
    protected_subpaths: Vec<PathBuf>,
    deny_read_paths: Vec<PathBuf>,
}

impl From<BuiltinSandboxDefaults> for SandboxConfig {
    fn from(defaults: BuiltinSandboxDefaults) -> Self {
        Self {
            enabled: defaults.enabled,
            allow_network: defaults.allow_network,
            allow_tool_caches: defaults.allow_tool_caches,
            enforce_file_tools: defaults.enforce_file_tools,
            linux_backend: defaults.linux_backend,
            writable_paths: defaults.writable_paths,
            protected_subpaths: defaults.protected_subpaths,
            deny_read_paths: defaults.deny_read_paths,
        }
    }
}

/// OS-level sandbox policy settings (`[sandbox]` in `config.toml`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "TOML [sandbox] table exposes independent boolean policy toggles"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    /// Whether OS-level sandboxing is enabled for subprocess execution.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether outbound network access is allowed inside the sandbox.
    #[serde(default = "default_allow_network")]
    pub allow_network: bool,
    /// Whether existing developer tool cache subdirectories are added to writable roots.
    #[serde(default = "default_allow_tool_caches")]
    pub allow_tool_caches: bool,
    /// Whether built-in file tools also enforce the sandbox path boundaries.
    #[serde(default = "default_enforce_file_tools")]
    pub enforce_file_tools: bool,
    /// Linux sandbox backend selection mode (see [`LinuxSandboxBackend`]).
    #[serde(default = "default_linux_backend")]
    pub linux_backend: LinuxSandboxBackend,
    /// Additional writable paths (absolute, `~/`-prefixed, `$XDG_*_HOME`-prefixed, or relative to
    /// `workdir`).
    #[serde(default = "default_writable_paths")]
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
        builtin_sandbox_defaults().clone()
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

        for path in resolve_unique_paths(
            &self.writable_paths,
            &canonical_workdir,
            &env_lookup,
            home.as_deref(),
        ) {
            push_unique_path(&mut writable_roots, &mut seen_writable, path);
        }

        let mut read_only_subpaths = resolve_unique_paths(
            &self.protected_subpaths,
            &canonical_workdir,
            &env_lookup,
            home.as_deref(),
        );
        let mut seen_ro: BTreeSet<PathBuf> = read_only_subpaths.iter().cloned().collect();
        if let Some(worktree) = resolve_git_worktree_dirs(&canonical_workdir) {
            for path in worktree.writable {
                push_unique_path(&mut writable_roots, &mut seen_writable, path);
            }
            for path in worktree.read_only {
                push_unique_path(&mut read_only_subpaths, &mut seen_ro, path);
            }
        }

        let deny_read_paths = resolve_unique_paths(
            &self.deny_read_paths,
            &canonical_workdir,
            &env_lookup,
            home.as_deref(),
        );

        SandboxSpec {
            workdir: canonical_workdir,
            writable_roots,
            read_only_subpaths,
            deny_read_paths,
            allow_network: self.allow_network,
            enforce_file_tools: self.enforce_file_tools,
            linux_backend: self.linux_backend,
        }
    }
}

fn builtin_sandbox_defaults() -> &'static SandboxConfig {
    BUILTIN_SANDBOX_DEFAULTS.get_or_init(|| {
        let parsed: BuiltinSandboxFile = toml::from_str(BUILTIN_SANDBOX_TOML)
            .expect("bundled crates/ox-core/config/sandbox.toml must be valid");
        SandboxConfig::from(parsed.sandbox)
    })
}

fn default_enabled() -> bool {
    builtin_sandbox_defaults().enabled
}

fn default_allow_network() -> bool {
    builtin_sandbox_defaults().allow_network
}

fn default_allow_tool_caches() -> bool {
    builtin_sandbox_defaults().allow_tool_caches
}

fn default_enforce_file_tools() -> bool {
    builtin_sandbox_defaults().enforce_file_tools
}

fn default_linux_backend() -> LinuxSandboxBackend {
    builtin_sandbox_defaults().linux_backend
}

fn default_writable_paths() -> Vec<PathBuf> {
    builtin_sandbox_defaults().writable_paths.clone()
}

fn default_protected_subpaths() -> Vec<PathBuf> {
    builtin_sandbox_defaults().protected_subpaths.clone()
}

fn default_deny_read_paths() -> Vec<PathBuf> {
    builtin_sandbox_defaults().deny_read_paths.clone()
}

fn best_effort_canonicalize(path: &Path) -> PathBuf {
    canonicalize_best_effort(path).unwrap_or_else(|| path.to_path_buf())
}

fn env_var_path(env_lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<PathBuf> {
    env_lookup(key)
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

fn push_unique_path(target: &mut Vec<PathBuf>, seen: &mut BTreeSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        target.push(path);
    }
}

fn collect_tool_cache_paths(
    env_lookup: &impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    let xdg_cache = env_var_path(env_lookup, "XDG_CACHE_HOME");
    if let Some(cache_dir) = cache_home_from(
        xdg_cache.as_deref().map(Path::as_os_str),
        home.map(Path::as_os_str),
    ) {
        paths.push(cache_dir);
    }

    if let Some(npm_cache) = env_var_path(env_lookup, "NPM_CONFIG_CACHE") {
        paths.push(npm_cache);
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join(".npm"));
    }

    let cargo_home =
        env_var_path(env_lookup, "CARGO_HOME").or_else(|| home.map(|h| h.join(".cargo")));
    if let Some(cargo_dir) = cargo_home {
        paths.push(cargo_dir.join("registry"));
        paths.push(cargo_dir.join("git"));
    }

    if let Some(gomodcache) = env_var_path(env_lookup, "GOMODCACHE") {
        paths.push(gomodcache);
    } else if let Some(gopath) = env_var_path(env_lookup, "GOPATH") {
        paths.push(gopath.join("pkg/mod"));
    } else if let Some(home_dir) = home {
        paths.push(home_dir.join("go/pkg/mod"));
    }

    #[cfg(target_os = "macos")]
    if let Some(home_dir) = home {
        paths.push(home_dir.join("Library/Caches"));
    }

    paths
}

fn resolve_unique_paths(
    raw_paths: &[PathBuf],
    workdir: &Path,
    env_lookup: &impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut resolved = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in raw_paths {
        if let Some(path) = resolve_config_path(raw, workdir, env_lookup, home) {
            push_unique_path(&mut resolved, &mut seen, path);
        }
    }
    resolved
}

fn resolve_config_path(
    raw: &Path,
    workdir: &Path,
    env_lookup: &impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let expanded = expand_sandbox_path(raw, env_lookup, home)?;
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        workdir.join(expanded)
    };
    Some(best_effort_canonicalize(&joined))
}

type XdgHomeResolver = fn(Option<&OsStr>, Option<&OsStr>) -> Option<PathBuf>;

const XDG_PREFIXES: &[(&str, &str, XdgHomeResolver)] = &[
    ("$XDG_DATA_HOME", "XDG_DATA_HOME", data_home_from),
    ("$XDG_STATE_HOME", "XDG_STATE_HOME", state_home_from),
    ("$XDG_CACHE_HOME", "XDG_CACHE_HOME", cache_home_from),
    ("$XDG_CONFIG_HOME", "XDG_CONFIG_HOME", config_home_from),
];

fn expand_sandbox_path(
    raw: &Path,
    env_lookup: &impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(raw_str) = raw.to_str() {
        for &(prefix, env_key, resolver) in XDG_PREFIXES {
            if raw_str == prefix {
                let xdg = env_var_path(env_lookup, env_key);
                return resolver(
                    xdg.as_deref().map(Path::as_os_str),
                    home.map(Path::as_os_str),
                );
            }
            if let Some(rest) = raw_str
                .strip_prefix(prefix)
                .and_then(|s| s.strip_prefix('/'))
            {
                let xdg = env_var_path(env_lookup, env_key);
                let base = resolver(
                    xdg.as_deref().map(Path::as_os_str),
                    home.map(Path::as_os_str),
                )?;
                let trimmed = rest.trim_start_matches('/');
                return Some(if trimmed.is_empty() {
                    base
                } else {
                    base.join(trimmed)
                });
            }
        }
    }
    expand_tilde(raw, home)
}

struct GitWorktreePaths {
    writable: Vec<PathBuf>,
    read_only: Vec<PathBuf>,
}

fn resolve_git_worktree_dirs(workdir: &Path) -> Option<GitWorktreePaths> {
    let dot_git = workdir.join(".git");
    if !dot_git.is_file() {
        return None;
    }

    let mut writable = Vec::new();
    let mut read_only = vec![dot_git.clone()];
    let Ok(content) = fs::read_to_string(&dot_git) else {
        return Some(GitWorktreePaths {
            writable,
            read_only,
        });
    };

    let Some(raw_gitdir) = content
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Some(GitWorktreePaths {
            writable,
            read_only,
        });
    };

    let gitdir_path = Path::new(raw_gitdir);
    let gitdir = best_effort_canonicalize(&if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        workdir.join(gitdir_path)
    });
    let canonical_dot_git = best_effort_canonicalize(&dot_git);
    let gitdir_valid = is_valid_worktree_gitdir(&gitdir, &canonical_dot_git);
    if gitdir_valid {
        writable.push(gitdir.clone());
    }
    read_only.push(gitdir.join("hooks"));
    read_only.push(gitdir.join("config"));

    let commondir_file = gitdir.join("commondir");
    if let Ok(raw_commondir) = fs::read_to_string(&commondir_file) {
        let trimmed = raw_commondir.trim();
        if !trimmed.is_empty() {
            let common_path = Path::new(trimmed);
            let commondir = best_effort_canonicalize(&if common_path.is_absolute() {
                common_path.to_path_buf()
            } else {
                gitdir.join(common_path)
            });
            if gitdir_valid
                && commondir != gitdir
                && is_valid_worktree_commondir(&commondir, &gitdir, workdir)
            {
                writable.push(commondir.clone());
            }
            read_only.push(commondir.join("hooks"));
            read_only.push(commondir.join("config"));
        }
    }

    Some(GitWorktreePaths {
        writable,
        read_only,
    })
}

fn is_valid_worktree_gitdir(gitdir: &Path, canonical_dot_git: &Path) -> bool {
    if !gitdir.is_dir() || !gitdir.join("HEAD").is_file() {
        return false;
    }
    let Ok(raw_backpointer) = fs::read_to_string(gitdir.join("gitdir")) else {
        return false;
    };
    let trimmed = raw_backpointer.trim();
    if trimmed.is_empty() {
        return false;
    }
    let back_path = Path::new(trimmed);
    let resolved_back = best_effort_canonicalize(&if back_path.is_absolute() {
        back_path.to_path_buf()
    } else {
        gitdir.join(back_path)
    });
    resolved_back == canonical_dot_git
}

fn is_valid_worktree_commondir(commondir: &Path, gitdir: &Path, workdir: &Path) -> bool {
    commondir.is_dir()
        && commondir != Path::new("/")
        && !workdir.starts_with(commondir)
        && commondir.join("HEAD").is_file()
        && commondir.join("objects").is_dir()
        && gitdir.starts_with(commondir.join("worktrees"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use indoc::indoc;
    use tempfile::TempDir;

    use super::{BUILTIN_SANDBOX_TOML, LinuxSandboxBackend, SandboxConfig};
    use crate::config::{Config, ConfigError};

    #[test]
    fn defaults_match_bundled_sandbox_toml_and_partial_overrides_inherit_defaults() {
        let from_bundled = Config::from_toml(BUILTIN_SANDBOX_TOML)
            .expect("bundled sandbox.toml must parse as Config")
            .sandbox;
        let cfg = SandboxConfig::default();
        assert_eq!(cfg, from_bundled);
        assert!(cfg.enabled);
        assert!(cfg.allow_network);
        assert!(cfg.allow_tool_caches);
        assert!(cfg.enforce_file_tools);
        assert_eq!(cfg.linux_backend, LinuxSandboxBackend::Auto);
        assert_eq!(cfg.writable_paths, Vec::<PathBuf>::new());
        assert_eq!(
            cfg.protected_subpaths,
            vec![
                PathBuf::from(".git/hooks"),
                PathBuf::from(".git/config"),
                PathBuf::from(".ox"),
            ]
        );
        assert_eq!(
            cfg.deny_read_paths,
            vec![
                PathBuf::from("~/.ssh"),
                PathBuf::from("~/.gnupg"),
                PathBuf::from("~/.aws"),
                PathBuf::from("~/.config/gh"),
                PathBuf::from("~/.netrc"),
                PathBuf::from("~/.kube"),
            ]
        );

        assert_eq!(
            Config::from_toml("").expect("empty config").sandbox,
            SandboxConfig::default()
        );
        assert_eq!(
            Config::from_toml("[sandbox]\n")
                .expect("empty sandbox table")
                .sandbox,
            SandboxConfig::default()
        );

        let partial = Config::from_toml(indoc! {r#"
            [sandbox]
            allow_network = false
            writable_paths = ["/var/tmp/custom"]
        "#})
        .expect("partial sandbox table")
        .sandbox;
        assert_eq!(
            partial,
            SandboxConfig {
                allow_network: false,
                writable_paths: vec![PathBuf::from("/var/tmp/custom")],
                ..SandboxConfig::default()
            }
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
            linux_backend = "bwrap"
            writable_paths = ["/var/tmp/custom", "~/scratch"]
            protected_subpaths = [".git/hooks"]
            deny_read_paths = ["~/.ssh"]
        "#};

        let cfg = Config::from_toml(raw).expect("parse sandbox config");
        assert!(!cfg.sandbox.enabled);
        assert!(!cfg.sandbox.allow_network);
        assert!(!cfg.sandbox.allow_tool_caches);
        assert!(!cfg.sandbox.enforce_file_tools);
        assert_eq!(cfg.sandbox.linux_backend, LinuxSandboxBackend::Bwrap);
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

        let invalid_backend = indoc! {r#"
            [sandbox]
            linux_backend = "seatbelt"
        "#};
        assert!(Config::from_toml(invalid_backend).is_err());
    }

    #[test]
    fn resolve_with_env_expands_tilde_includes_cache_subdirectories_only_and_deduplicates() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let custom_tmp = dir.path().join("tmpdir");
        let cargo_root = home.join(".cargo");
        let cargo_registry = cargo_root.join("registry");
        let cargo_bin = cargo_root.join("bin");
        let go_root = home.join("go");
        let go_mod = go_root.join("pkg/mod");
        let rustup_root = home.join(".rustup");
        let extra_write = dir.path().join("extra-write");

        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&custom_tmp).expect("create tmpdir");
        fs::create_dir_all(&cargo_registry).expect("create cargo registry");
        fs::create_dir_all(&cargo_bin).expect("create cargo bin");
        fs::create_dir_all(&go_mod).expect("create go mod cache");
        fs::create_dir_all(&rustup_root).expect("create rustup");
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
        let canonical_tmp = fs::canonicalize(Path::new("/tmp")).expect("canonical /tmp");
        let canonical_custom_tmp = fs::canonicalize(&custom_tmp).expect("canonical tmpdir");
        let canonical_cargo_registry =
            fs::canonicalize(&cargo_registry).expect("canonical cargo registry");
        let canonical_cargo_root = fs::canonicalize(&cargo_root).expect("canonical cargo root");
        let canonical_go_mod = fs::canonicalize(&go_mod).expect("canonical go mod");
        let canonical_go_root = fs::canonicalize(&go_root).expect("canonical go root");
        let canonical_rustup = fs::canonicalize(&rustup_root).expect("canonical rustup");
        let canonical_extra = fs::canonicalize(&extra_write).expect("canonical extra");

        assert_eq!(spec.workdir, canonical_workdir);
        assert!(spec.writable_roots.contains(&canonical_workdir));
        assert!(spec.writable_roots.contains(&canonical_tmp));
        assert!(spec.writable_roots.contains(&canonical_custom_tmp));
        assert!(spec.writable_roots.contains(&canonical_cargo_registry));
        assert!(spec.writable_roots.contains(&canonical_go_mod));
        assert!(!spec.writable_roots.contains(&canonical_cargo_root));
        assert!(!spec.writable_roots.contains(&canonical_go_root));
        assert!(!spec.writable_roots.contains(&canonical_rustup));
        assert!(spec.writable_roots.contains(&canonical_extra));
        assert!(
            spec.writable_roots
                .contains(&canonical_workdir.join("relative-out"))
        );
        assert!(spec.writable_roots.contains(&canonical_home.join("notes")));

        let extra_count = spec
            .writable_roots
            .iter()
            .filter(|p| *p == &canonical_extra)
            .count();
        assert_eq!(extra_count, 1);

        assert!(!spec.writable_roots.contains(&canonical_home.join(".npm")));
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
        assert!(spec.deny_read_paths.contains(&canonical_home.join(".ssh")));
        assert!(spec.deny_read_paths.contains(&canonical_home.join(".aws")));
    }

    #[test]
    fn resolve_with_env_omits_caches_when_disabled_even_with_home_set() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let cargo_registry = home.join(".cargo/registry");
        fs::create_dir_all(&cargo_registry).expect("create cargo registry");
        fs::create_dir_all(&workdir).expect("create workdir");

        let env = BTreeMap::from([("HOME", home.display().to_string())]);
        let cfg = SandboxConfig {
            allow_tool_caches: false,
            ..SandboxConfig::default()
        };

        let spec = cfg.resolve_with_env(&workdir, |k| env.get(k).cloned());
        let canonical_cargo_registry =
            fs::canonicalize(&cargo_registry).expect("canonical cargo registry");
        assert!(!spec.writable_roots.contains(&canonical_cargo_registry));
        assert_ne!(spec.deny_read_paths, Vec::<PathBuf>::new());
    }

    #[test]
    fn resolve_with_env_skips_tilde_paths_when_home_unset() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("workspace");
        fs::create_dir_all(&workdir).expect("create workdir");

        let spec = SandboxConfig::default().resolve_with_env(&workdir, |_| None);
        assert_eq!(spec.deny_read_paths, Vec::<PathBuf>::new());
    }

    #[test]
    fn resolve_with_env_expands_explicit_xdg_prefixes() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let xdg_data = dir.path().join("custom-data");
        let xdg_state = dir.path().join("custom-state");
        let xdg_cache = dir.path().join("custom-cache");
        let xdg_config = dir.path().join("custom-config");
        for path in [
            &home,
            &workdir,
            &xdg_data,
            &xdg_state,
            &xdg_cache,
            &xdg_config,
        ] {
            fs::create_dir_all(path).expect("create test dir");
        }

        let canonical_workdir = fs::canonicalize(&workdir).expect("canonical workdir");
        let canonical_data = fs::canonicalize(&xdg_data).expect("canonical xdg data");
        let canonical_state = fs::canonicalize(&xdg_state).expect("canonical xdg state");
        let canonical_cache = fs::canonicalize(&xdg_cache).expect("canonical xdg cache");
        let canonical_config = fs::canonicalize(&xdg_config).expect("canonical xdg config");

        let cfg = SandboxConfig {
            writable_paths: vec![
                PathBuf::from("$XDG_DATA_HOME/agent-memory"),
                PathBuf::from("$XDG_STATE_HOME///ox/runs"),
                PathBuf::from("$XDG_CACHE_HOME"),
                PathBuf::from("$XDG_CONFIG_HOME/"),
                PathBuf::from("$XDG_DATA_HOME_EXTRA/literal"),
            ],
            protected_subpaths: vec![PathBuf::from("$XDG_STATE_HOME/ox/trusted.toml")],
            deny_read_paths: vec![PathBuf::from("$XDG_CONFIG_HOME/gh")],
            ..SandboxConfig::default()
        };
        let env = BTreeMap::from([
            ("HOME", home.display().to_string()),
            ("XDG_DATA_HOME", xdg_data.display().to_string()),
            ("XDG_STATE_HOME", xdg_state.display().to_string()),
            ("XDG_CACHE_HOME", xdg_cache.display().to_string()),
            ("XDG_CONFIG_HOME", xdg_config.display().to_string()),
        ]);

        let spec = cfg.resolve_with_env(&workdir, |k| env.get(k).cloned());

        assert!(
            spec.writable_roots
                .contains(&canonical_data.join("agent-memory"))
        );
        assert!(
            spec.writable_roots
                .contains(&canonical_state.join("ox/runs"))
        );
        assert!(spec.writable_roots.contains(&canonical_cache));
        assert!(spec.writable_roots.contains(&canonical_config));
        assert!(
            spec.writable_roots
                .contains(&canonical_workdir.join("$XDG_DATA_HOME_EXTRA/literal"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_state.join("ox/trusted.toml"))
        );
        assert!(spec.deny_read_paths.contains(&canonical_config.join("gh")));
    }

    #[test]
    fn resolve_with_env_falls_back_to_home_for_relative_xdg_and_skips_when_home_unset() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let workdir = dir.path().join("workspace");
        let xdg_data = dir.path().join("custom-data");
        fs::create_dir_all(home.join(".cache")).expect("create home cache");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&xdg_data).expect("create xdg data");

        let canonical_home = fs::canonicalize(&home).expect("canonical home");
        let canonical_workdir = fs::canonicalize(&workdir).expect("canonical workdir");
        let canonical_data = fs::canonicalize(&xdg_data).expect("canonical xdg data");

        let cfg = SandboxConfig {
            writable_paths: vec![
                PathBuf::from("$XDG_DATA_HOME/agent-memory"),
                PathBuf::from("$XDG_STATE_HOME/ox/runs"),
                PathBuf::from("$XDG_CACHE_HOME"),
                PathBuf::from("$XDG_CONFIG_HOME"),
            ],
            protected_subpaths: vec![PathBuf::from("$XDG_STATE_HOME/ox/trusted.toml")],
            deny_read_paths: vec![PathBuf::from("$XDG_CONFIG_HOME/gh")],
            ..SandboxConfig::default()
        };

        let relative_env = BTreeMap::from([
            ("HOME", home.display().to_string()),
            ("XDG_DATA_HOME", "relative/data".to_owned()),
            ("XDG_STATE_HOME", "relative/state".to_owned()),
            ("XDG_CACHE_HOME", "relative/cache".to_owned()),
            ("XDG_CONFIG_HOME", String::new()),
        ]);
        let fallback_spec = cfg.resolve_with_env(&workdir, |k| relative_env.get(k).cloned());

        assert!(
            fallback_spec
                .writable_roots
                .contains(&canonical_home.join(".local/share/agent-memory"))
        );
        assert!(
            fallback_spec
                .writable_roots
                .contains(&canonical_home.join(".local/state/ox/runs"))
        );
        assert!(
            fallback_spec
                .writable_roots
                .contains(&canonical_home.join(".cache"))
        );
        assert!(
            fallback_spec
                .writable_roots
                .contains(&canonical_home.join(".config"))
        );
        assert!(
            !fallback_spec
                .writable_roots
                .contains(&canonical_workdir.join("relative/cache"))
        );
        assert!(
            fallback_spec
                .read_only_subpaths
                .contains(&canonical_home.join(".local/state/ox/trusted.toml"))
        );
        assert!(
            fallback_spec
                .deny_read_paths
                .contains(&canonical_home.join(".config/gh"))
        );

        let unset_home_env = BTreeMap::from([
            ("XDG_DATA_HOME", xdg_data.display().to_string()),
            ("XDG_STATE_HOME", "relative/state".to_owned()),
        ]);
        let unset_home_spec = cfg.resolve_with_env(&workdir, |k| unset_home_env.get(k).cloned());

        assert!(
            unset_home_spec
                .writable_roots
                .contains(&canonical_data.join("agent-memory"))
        );
        assert!(
            !unset_home_spec
                .writable_roots
                .iter()
                .any(|p| p.to_string_lossy().contains("$XDG_STATE_HOME"))
        );
        assert_eq!(unset_home_spec.read_only_subpaths, Vec::<PathBuf>::new());
        assert_eq!(unset_home_spec.deny_read_paths, Vec::<PathBuf>::new());
    }

    #[test]
    fn resolve_with_env_protects_git_worktree_pointer_and_common_dir() {
        let dir = TempDir::new().expect("tempdir");
        let common_git = dir.path().join("repo/.git");
        let worktree_gitdir = common_git.join("worktrees/wt-1");
        let workdir = dir.path().join("wt-1");
        fs::create_dir_all(&worktree_gitdir).expect("create worktree gitdir");
        fs::create_dir_all(common_git.join("objects")).expect("create common objects");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::write(common_git.join("HEAD"), "ref: refs/heads/main\n").expect("write common HEAD");
        fs::write(worktree_gitdir.join("HEAD"), "ref: refs/heads/wt-1\n")
            .expect("write worktree HEAD");
        fs::write(
            worktree_gitdir.join("gitdir"),
            format!("{}\n", workdir.join(".git").display()),
        )
        .expect("write gitdir back-pointer");
        fs::write(worktree_gitdir.join("commondir"), "../..\n").expect("write commondir");
        fs::write(
            workdir.join(".git"),
            format!("gitdir: {}\n", worktree_gitdir.display()),
        )
        .expect("write .git file");

        let spec = SandboxConfig::default().resolve_with_env(&workdir, |_| None);
        let canonical_workdir = fs::canonicalize(&workdir).expect("canonical workdir");
        let canonical_gitdir = fs::canonicalize(&worktree_gitdir).expect("canonical gitdir");
        let canonical_common = fs::canonicalize(&common_git).expect("canonical common");

        assert!(spec.writable_roots.contains(&canonical_gitdir));
        assert!(spec.writable_roots.contains(&canonical_common));
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_workdir.join(".git"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_gitdir.join("hooks"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_gitdir.join("config"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_common.join("hooks"))
        );
        assert!(
            spec.read_only_subpaths
                .contains(&canonical_common.join("config"))
        );
        assert_eq!(spec.linux_backend, LinuxSandboxBackend::Auto);

        let landlock_cfg = SandboxConfig {
            linux_backend: LinuxSandboxBackend::Landlock,
            ..SandboxConfig::default()
        };
        let landlock_spec = landlock_cfg.resolve_with_env(&workdir, |_| None);
        assert_eq!(landlock_spec.linux_backend, LinuxSandboxBackend::Landlock);
    }

    #[test]
    fn resolve_with_env_rejects_forged_git_worktree_writable_expansion() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("untrusted");
        let external = dir.path().join("external");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&external).expect("create external");

        // Forged .git pointing at `/` must not add `/` to writable_roots.
        fs::write(workdir.join(".git"), "gitdir: /\n").expect("write forged root .git");
        let root_spec = SandboxConfig::default().resolve_with_env(&workdir, |_| None);
        let canonical_workdir = fs::canonicalize(&workdir).expect("canonical workdir");
        assert!(!root_spec.writable_roots.contains(&PathBuf::from("/")));
        assert!(
            root_spec
                .read_only_subpaths
                .contains(&canonical_workdir.join(".git"))
        );

        // Forged .git pointing at an external dir without a matching back-pointer must not
        // expand writable_roots, while still protecting hooks and config.
        fs::write(external.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::write(
            workdir.join(".git"),
            format!("gitdir: {}\n", external.display()),
        )
        .expect("write forged external .git");
        let ext_spec = SandboxConfig::default().resolve_with_env(&workdir, |_| None);
        let canonical_external = fs::canonicalize(&external).expect("canonical external");
        assert!(!ext_spec.writable_roots.contains(&canonical_external));
        assert!(
            ext_spec
                .read_only_subpaths
                .contains(&canonical_external.join("hooks"))
        );
        assert!(
            ext_spec
                .read_only_subpaths
                .contains(&canonical_external.join("config"))
        );

        // Local fake_gitdir with valid HEAD + back-pointer pointing commondir at an external repo
        // must not add that external repo to writable_roots because gitdir is not under
        // <commondir>/worktrees/.
        let victim_repo_git = dir.path().join("victim/.git");
        let fake_gitdir = workdir.join("fake_gitdir");
        fs::create_dir_all(victim_repo_git.join("objects")).expect("create victim objects");
        fs::write(victim_repo_git.join("HEAD"), "ref: refs/heads/main\n")
            .expect("write victim HEAD");
        fs::create_dir_all(&fake_gitdir).expect("create fake_gitdir");
        fs::write(fake_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("write fake HEAD");
        fs::write(
            fake_gitdir.join("gitdir"),
            format!("{}\n", workdir.join(".git").display()),
        )
        .expect("write fake back-pointer");
        fs::write(
            fake_gitdir.join("commondir"),
            format!("{}\n", victim_repo_git.display()),
        )
        .expect("write forged commondir");
        fs::write(
            workdir.join(".git"),
            format!("gitdir: {}\n", fake_gitdir.display()),
        )
        .expect("write .git pointing to fake_gitdir");

        let forged_common_spec = SandboxConfig::default().resolve_with_env(&workdir, |_| None);
        let canonical_victim = fs::canonicalize(&victim_repo_git).expect("canonical victim");
        assert!(
            !forged_common_spec
                .writable_roots
                .contains(&canonical_victim)
        );
        assert!(
            forged_common_spec
                .read_only_subpaths
                .contains(&canonical_victim.join("hooks"))
        );
        assert!(
            forged_common_spec
                .read_only_subpaths
                .contains(&canonical_victim.join("config"))
        );
    }

    #[test]
    fn resolve_with_env_resolves_symlinks_before_parent_dir_and_follows_broken_symlinks() {
        let dir = TempDir::new().expect("tempdir");
        let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
        let workdir = dir.path().join("workspace");
        let real_parent = dir.path().join("real_parent");
        let real_target = real_parent.join("target");
        let link = workdir.join("link");
        let broken_secret = workdir.join("broken_secret");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&real_target).expect("create real_target");
        symlink(&real_target, &link).expect("create symlink");
        symlink(dir.path().join("vault/missing_key"), &broken_secret)
            .expect("create broken symlink");

        let cfg = SandboxConfig {
            allow_tool_caches: false,
            writable_paths: vec![PathBuf::from("link/../missing_sibling")],
            deny_read_paths: vec![PathBuf::from("broken_secret")],
            ..SandboxConfig::default()
        };

        let spec = cfg.resolve_with_env(&workdir, |_| None);

        assert!(
            spec.writable_roots
                .contains(&canonical_root.join("real_parent/missing_sibling"))
        );
        assert!(
            spec.deny_read_paths
                .contains(&canonical_root.join("vault/missing_key"))
        );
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
            format!(r#"package_roots = ["{pkg_path}"]"#),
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
