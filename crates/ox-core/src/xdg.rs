//! XDG Base Directory resolution helpers.

use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;

/// Returns the XDG config directory (`$XDG_CONFIG_HOME` or `$HOME/.config`).
pub fn config_home() -> Option<PathBuf> {
    config_home_from(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG config directory from explicit `XDG_CONFIG_HOME` and `HOME` values.
pub fn config_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".config"])
}

/// Returns the XDG data directory (`$XDG_DATA_HOME` or `$HOME/.local/share`).
pub fn data_home() -> Option<PathBuf> {
    data_home_from(
        env::var_os("XDG_DATA_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG data directory from explicit `XDG_DATA_HOME` and `HOME` values.
pub fn data_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "share"])
}

/// Returns the XDG state directory (`$XDG_STATE_HOME` or `$HOME/.local/state`).
pub fn state_home() -> Option<PathBuf> {
    state_home_from(
        env::var_os("XDG_STATE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG state directory from explicit `XDG_STATE_HOME` and `HOME` values.
pub fn state_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_dir(xdg, home, &[".local", "state"])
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
    fn config_home_reads_process_env() {
        _ = config_home();
    }

    #[test]
    fn config_home_from_prefers_xdg_then_home_and_ignores_empty() {
        assert_eq!(
            config_home_from(Some(OsStr::new("/xdg/config")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg/config"))
        );
        assert_eq!(
            config_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(
            config_home_from(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(config_home_from(None, Some(OsStr::new(""))), None);
        assert_eq!(config_home_from(None, None), None);
    }

    #[test]
    fn data_home_reads_process_env() {
        _ = data_home();
    }

    #[test]
    fn data_home_from_prefers_xdg_then_home_and_ignores_empty() {
        assert_eq!(
            data_home_from(Some(OsStr::new("/xdg/data")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg/data"))
        );
        assert_eq!(
            data_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/share"))
        );
        assert_eq!(
            data_home_from(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/share"))
        );
        assert_eq!(data_home_from(None, Some(OsStr::new(""))), None);
        assert_eq!(data_home_from(None, None), None);
    }

    #[test]
    fn state_home_reads_process_env() {
        _ = state_home();
    }

    #[test]
    fn state_home_from_prefers_xdg_then_home_and_ignores_empty() {
        assert_eq!(
            state_home_from(Some(OsStr::new("/xdg/state")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg/state"))
        );
        assert_eq!(
            state_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(
            state_home_from(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(state_home_from(None, Some(OsStr::new(""))), None);
        assert_eq!(state_home_from(None, None), None);
    }
}
