//! XDG Base Directory resolution helpers.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Returns the XDG config directory (`$XDG_CONFIG_HOME` when absolute, or `$HOME/.config`).
pub fn config_home() -> Option<PathBuf> {
    config_home_from(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG config directory from explicit `XDG_CONFIG_HOME` and `HOME` values, ignoring
/// empty or relative `XDG_CONFIG_HOME` values.
pub fn config_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".config"])
}

/// Returns the XDG data directory (`$XDG_DATA_HOME` when absolute, or `$HOME/.local/share`).
pub fn data_home() -> Option<PathBuf> {
    data_home_from(
        env::var_os("XDG_DATA_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG data directory from explicit `XDG_DATA_HOME` and `HOME` values, ignoring empty
/// or relative `XDG_DATA_HOME` values.
pub fn data_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "share"])
}

/// Returns absolute paths from `$XDG_DATA_DIRS` in order, skipping empty and relative entries.
pub fn data_dirs() -> Vec<PathBuf> {
    data_dirs_from(env::var_os("XDG_DATA_DIRS").as_deref())
}

/// Splits an explicit `XDG_DATA_DIRS` value into absolute paths in order, skipping empty and
/// relative entries.
pub fn data_dirs_from(xdg: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(raw) = xdg.filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    env::split_paths(raw)
        .filter(|path| path.is_absolute())
        .collect()
}

/// Returns the XDG state directory (`$XDG_STATE_HOME` when absolute, or `$HOME/.local/state`).
pub fn state_home() -> Option<PathBuf> {
    state_home_from(
        env::var_os("XDG_STATE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG state directory from explicit `XDG_STATE_HOME` and `HOME` values, ignoring
/// empty or relative `XDG_STATE_HOME` values.
pub fn state_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "state"])
}

/// Returns the XDG cache directory (`$XDG_CACHE_HOME` when absolute, or `$HOME/.cache`).
pub fn cache_home() -> Option<PathBuf> {
    cache_home_from(
        env::var_os("XDG_CACHE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG cache directory from explicit `XDG_CACHE_HOME` and `HOME` values, ignoring
/// empty or relative `XDG_CACHE_HOME` values.
pub fn cache_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".cache"])
}

/// Returns the XDG runtime directory (`$XDG_RUNTIME_DIR`), if set to an absolute path.
pub fn runtime_dir() -> Option<PathBuf> {
    runtime_dir_from(env::var_os("XDG_RUNTIME_DIR").as_deref())
}

/// Resolves the XDG runtime directory from an explicit `XDG_RUNTIME_DIR` value, ignoring empty
/// or relative paths.
pub fn runtime_dir_from(xdg: Option<&OsStr>) -> Option<PathBuf> {
    xdg.map(Path::new)
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
}

/// Resolves a state file path under `$XDG_STATE_HOME/ox/<relative>`.
///
/// Prefers a non-empty `override_path`, then a non-empty environment variable named by `env_var`,
/// and finally [`state_home`] joined with `"ox"` and `relative`.
pub fn resolve_state_path(
    override_path: Option<&Path>,
    env_var: Option<&str>,
    relative: &str,
) -> Option<PathBuf> {
    let from_env = env_var.and_then(env::var_os);
    resolve_state_path_from(override_path, from_env.as_deref(), state_home(), relative)
}

/// Resolves a state file path from explicit `override_path`, `env_value`, and `state_home` values.
pub fn resolve_state_path_from(
    override_path: Option<&Path>,
    env_value: Option<&OsStr>,
    state_home: Option<PathBuf>,
    relative: &str,
) -> Option<PathBuf> {
    if let Some(path) = override_path.filter(|p| !p.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    if let Some(val) = env_value.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(val));
    }
    Some(state_home?.join("ox").join(relative))
}

fn resolve_dir(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback_segments: &[&str],
) -> Option<PathBuf> {
    if let Some(dir) = xdg.map(Path::new).filter(|path| path.is_absolute()) {
        return Some(dir.to_path_buf());
    }

    let mut path = PathBuf::from(home.filter(|value| !value.is_empty())?);
    for segment in fallback_segments {
        path.push(segment);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    use super::{
        cache_home_from, config_home_from, data_dirs_from, data_home_from, resolve_state_path_from,
        runtime_dir_from, state_home_from,
    };

    #[test]
    fn xdg_home_helpers_prefer_absolute_xdg_then_home_and_ignore_empty_or_relative() {
        type Resolver = fn(Option<&OsStr>, Option<&OsStr>) -> Option<PathBuf>;

        let helpers: [(&str, Resolver, &str, &str); 4] = [
            ("config", config_home_from, "/xdg/config", "/home/u/.config"),
            ("data", data_home_from, "/xdg/data", "/home/u/.local/share"),
            (
                "state",
                state_home_from,
                "/xdg/state",
                "/home/u/.local/state",
            ),
            ("cache", cache_home_from, "/xdg/cache", "/home/u/.cache"),
        ];

        for (label, resolver, xdg_dir, fallback_dir) in helpers {
            assert_eq!(
                resolver(Some(OsStr::new(xdg_dir)), Some(OsStr::new("/home/u"))),
                Some(PathBuf::from(xdg_dir)),
                "{label}: explicit XDG var"
            );
            assert_eq!(
                resolver(Some(OsStr::new(xdg_dir)), None),
                Some(PathBuf::from(xdg_dir)),
                "{label}: explicit XDG var without HOME"
            );
            assert_eq!(
                resolver(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
                Some(PathBuf::from(fallback_dir)),
                "{label}: empty XDG falls back to HOME"
            );
            assert_eq!(
                resolver(
                    Some(OsStr::new("relative/dir")),
                    Some(OsStr::new("/home/u"))
                ),
                Some(PathBuf::from(fallback_dir)),
                "{label}: relative XDG falls back to HOME"
            );
            assert_eq!(
                resolver(Some(OsStr::new("relative/dir")), None),
                None,
                "{label}: relative XDG without HOME returns None"
            );
            assert_eq!(
                resolver(None, Some(OsStr::new("/home/u"))),
                Some(PathBuf::from(fallback_dir)),
                "{label}: missing XDG falls back to HOME"
            );
            assert_eq!(
                resolver(None, Some(OsStr::new(""))),
                None,
                "{label}: empty HOME returns None"
            );
            assert_eq!(resolver(None, None), None, "{label}: both missing");
        }
    }

    #[test]
    fn data_dirs_from_splits_paths_and_skips_empty_and_relative_entries() {
        let joined = std::env::join_paths([
            "/nix/store/ox/share",
            "",
            "relative/share",
            "./dot-relative",
            "/usr/local/share",
        ])
        .expect("join paths");
        assert_eq!(
            data_dirs_from(Some(&joined)),
            vec![
                PathBuf::from("/nix/store/ox/share"),
                PathBuf::from("/usr/local/share"),
            ]
        );

        assert_eq!(
            data_dirs_from(Some(OsStr::new("relative/only"))),
            Vec::<PathBuf>::new()
        );
        assert_eq!(data_dirs_from(Some(OsStr::new(""))), Vec::<PathBuf>::new());
        assert_eq!(data_dirs_from(None), Vec::<PathBuf>::new());
    }

    #[test]
    fn runtime_dir_from_returns_absolute_value_only() {
        assert_eq!(
            runtime_dir_from(Some(OsStr::new("/run/user/1000"))),
            Some(PathBuf::from("/run/user/1000"))
        );
        assert_eq!(runtime_dir_from(Some(OsStr::new("relative/run"))), None);
        assert_eq!(runtime_dir_from(Some(OsStr::new(""))), None);
        assert_eq!(runtime_dir_from(None), None);
    }

    #[test]
    fn resolve_state_path_from_prefers_override_then_env_then_state_home() {
        let state = Some(PathBuf::from("/xdg/state"));
        let cases = [
            (
                "override wins over env and state_home",
                Some(Path::new("/override/db")),
                Some(OsStr::new("/env/db")),
                state.clone(),
                Some(PathBuf::from("/override/db")),
            ),
            (
                "empty override falls back to env",
                Some(Path::new("")),
                Some(OsStr::new("/env/db")),
                state.clone(),
                Some(PathBuf::from("/env/db")),
            ),
            (
                "empty env falls back to state_home",
                None,
                Some(OsStr::new("")),
                state,
                Some(PathBuf::from("/xdg/state/ox/stats.db")),
            ),
            (
                "missing state_home returns None when override and env absent",
                None,
                None,
                None,
                None,
            ),
        ];

        for (label, override_path, env_value, state_home, expected) in cases {
            assert_eq!(
                resolve_state_path_from(override_path, env_value, state_home, "stats.db"),
                expected,
                "case `{label}`"
            );
        }
    }
}
