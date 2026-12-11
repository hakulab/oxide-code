//! XDG Base Directory resolution helpers.

use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;

use etcetera::BaseStrategy as _;
use etcetera::base_strategy::Xdg;

/// Returns the XDG config directory (`$XDG_CONFIG_HOME` or `$HOME/.config`).
pub fn config_home() -> Option<PathBuf> {
    resolve_live("XDG_CONFIG_HOME", |strategy| Some(strategy.config_dir()))
}

/// Resolves the XDG config directory from explicit `XDG_CONFIG_HOME` and `HOME` values.
pub fn config_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".config"])
}

/// Returns the XDG data directory (`$XDG_DATA_HOME` or `$HOME/.local/share`).
pub fn data_home() -> Option<PathBuf> {
    resolve_live("XDG_DATA_HOME", |strategy| Some(strategy.data_dir()))
}

/// Resolves the XDG data directory from explicit `XDG_DATA_HOME` and `HOME` values.
pub fn data_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "share"])
}

/// Returns the XDG state directory (`$XDG_STATE_HOME` or `$HOME/.local/state`).
pub fn state_home() -> Option<PathBuf> {
    resolve_live("XDG_STATE_HOME", |strategy| strategy.state_dir())
}

/// Resolves the XDG state directory from explicit `XDG_STATE_HOME` and `HOME` values.
pub fn state_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "state"])
}

fn resolve_live(var: &str, from_xdg: impl FnOnce(Xdg) -> Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = env::var_os(var).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    Xdg::new().ok().and_then(from_xdg)
}

fn resolve_dir(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback_segments: &[&str],
) -> Option<PathBuf> {
    if let Some(dir) = xdg.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir));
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
    use std::path::PathBuf;

    use super::{
        config_home, config_home_from, data_home, data_home_from, state_home, state_home_from,
    };

    #[test]
    fn xdg_home_helpers_prefer_xdg_then_home_and_ignore_empty() {
        type Resolver = fn(Option<&OsStr>, Option<&OsStr>) -> Option<PathBuf>;

        let helpers: [(&str, Resolver, &str, &str); 3] = [
            ("config", config_home_from, "/xdg/config", "/home/u/.config"),
            ("data", data_home_from, "/xdg/data", "/home/u/.local/share"),
            (
                "state",
                state_home_from,
                "/xdg/state",
                "/home/u/.local/state",
            ),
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
    fn xdg_live_helpers_return_paths_when_home_is_available() {
        if std::env::var_os("HOME").is_some() {
            assert!(config_home().is_some());
            assert!(data_home().is_some());
            assert!(state_home().is_some());
        }
    }
}
