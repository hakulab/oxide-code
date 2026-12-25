//! Working-directory formatter for the built-in `dir` statusline segment.

use std::path::{Component, Path, PathBuf};

use crate::color::sanitize_plain_text;
use crate::config::{DirConfig, DirStyle};

/// Returns the current user's home directory from environment variables, if set and non-empty.
pub(crate) fn current_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Formats `cwd` according to `config`, returning `None` when `cwd` is empty.
pub(crate) fn format_dir(
    cwd: &str,
    home: Option<&Path>,
    git_root: Option<&Path>,
    config: DirConfig,
    ascii: bool,
) -> Option<String> {
    if cwd.trim().is_empty() {
        return None;
    }

    let path = Path::new(cwd);
    let home = home.filter(|h| !h.as_os_str().is_empty());

    let raw = match config.style {
        DirStyle::Basename => format_basename(path, home),
        DirStyle::Fish => format_fish(path, home, config.max_depth, ascii),
        DirStyle::RelativeToGit => {
            format_relative_to_git(path, home, git_root, config.max_depth, ascii)
        }
        DirStyle::Full => format_full(path, home, config.max_depth, ascii),
    };

    let clean = sanitize_plain_text(&raw);
    (!clean.is_empty()).then(|| clean.into_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathPrefix {
    None,
    Home,
    Root,
}

fn format_basename(path: &Path, home: Option<&Path>) -> String {
    let collapsed = ox_sys::fs::collapse_tilde(path, home);
    if collapsed != path && collapsed == Path::new("~") {
        return "~".to_owned();
    }
    if let Some(name) = path.file_name() {
        return name.to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

fn format_fish(path: &Path, home: Option<&Path>, max_depth: Option<usize>, ascii: bool) -> String {
    let (prefix, segments) = split_display_path(path, home);
    if segments.is_empty() {
        return match prefix {
            PathPrefix::Home => "~".to_owned(),
            PathPrefix::Root => "/".to_owned(),
            PathPrefix::None => path.to_string_lossy().into_owned(),
        };
    }

    let abbreviated = abbreviate_fish_segments(&segments);
    join_with_max_depth(prefix, &abbreviated, max_depth, ascii)
}

fn format_relative_to_git(
    path: &Path,
    home: Option<&Path>,
    git_root: Option<&Path>,
    max_depth: Option<usize>,
    ascii: bool,
) -> String {
    let Some(root) = git_root else {
        return format_basename(path, home);
    };
    let Ok(rel) = path.strip_prefix(root) else {
        return format_basename(path, home);
    };

    let repo_name = root.file_name().map_or_else(
        || root.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut segments = vec![repo_name];
    for comp in rel.components() {
        if let Component::Normal(part) = comp {
            segments.push(part.to_string_lossy().into_owned());
        }
    }
    join_with_max_depth(PathPrefix::None, &segments, max_depth, ascii)
}

fn format_full(path: &Path, home: Option<&Path>, max_depth: Option<usize>, ascii: bool) -> String {
    let (prefix, segments) = split_display_path(path, home);
    join_with_max_depth(prefix, &segments, max_depth, ascii)
}

fn split_display_path(path: &Path, home: Option<&Path>) -> (PathPrefix, Vec<String>) {
    let collapsed = ox_sys::fs::collapse_tilde(path, home);
    if collapsed != path {
        if collapsed == Path::new("~") {
            return (PathPrefix::Home, Vec::new());
        }
        if let Ok(rel) = collapsed.strip_prefix("~") {
            let mut segments = Vec::new();
            for comp in rel.components() {
                if let Component::Normal(part) = comp {
                    segments.push(part.to_string_lossy().into_owned());
                }
            }
            return (PathPrefix::Home, segments);
        }
    }

    let mut has_root = false;
    let mut segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => has_root = true,
            Component::Prefix(prefix) => {
                segments.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::Normal(part) => segments.push(part.to_string_lossy().into_owned()),
            Component::CurDir => segments.push(".".to_owned()),
            Component::ParentDir => segments.push("..".to_owned()),
        }
    }
    let prefix = if has_root {
        PathPrefix::Root
    } else {
        PathPrefix::None
    };
    (prefix, segments)
}

fn abbreviate_fish_segments(segments: &[String]) -> Vec<String> {
    let last_idx = segments.len().saturating_sub(1);
    segments
        .iter()
        .enumerate()
        .map(|(idx, seg)| {
            if idx == last_idx {
                seg.clone()
            } else {
                abbreviate_component(seg)
            }
        })
        .collect()
}

fn abbreviate_component(component: &str) -> String {
    let mut chars = component.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if first == '.' {
        match chars.next() {
            Some(second) => format!(".{second}"),
            None => ".".to_owned(),
        }
    } else {
        first.to_string()
    }
}

fn join_with_max_depth(
    prefix: PathPrefix,
    segments: &[String],
    max_depth: Option<usize>,
    ascii: bool,
) -> String {
    if segments.is_empty() {
        return match prefix {
            PathPrefix::Home => "~".to_owned(),
            PathPrefix::Root => "/".to_owned(),
            PathPrefix::None => String::new(),
        };
    }

    if let Some(depth) = max_depth {
        let keep = depth.max(1);
        let total = segments.len() + usize::from(prefix == PathPrefix::Home);
        if total > keep {
            let ellipsis = if ascii { "..." } else { "…" };
            let tail_start = segments.len().saturating_sub(keep);
            let tail = segments[tail_start..].join("/");
            return format!("{ellipsis}/{tail}");
        }
    }

    let joined = segments.join("/");
    match prefix {
        PathPrefix::Root => format!("/{joined}"),
        PathPrefix::Home => format!("~/{joined}"),
        PathPrefix::None => joined,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::format_dir;
    use crate::config::{DirConfig, DirStyle};

    #[test]
    fn basename_handles_home_root_nested_and_empty_paths() {
        let home = Some(Path::new("/home/user"));
        let cfg = DirConfig::default();

        let cases = [
            ("", None),
            ("   ", None),
            ("/home/user", Some("~")),
            ("/home/user/", Some("~")),
            ("/", Some("/")),
            ("/home/user/src/oxide-code", Some("oxide-code")),
            ("oxide-code", Some("oxide-code")),
        ];

        for (cwd, expected) in cases {
            assert_eq!(
                format_dir(cwd, home, None, cfg, false).as_deref(),
                expected,
                "cwd={cwd:?}"
            );
        }
    }

    #[test]
    fn fish_style_abbreviates_ancestors_dotfiles_and_applies_max_depth() {
        let home = Some(Path::new("/home/user"));
        let cfg = DirConfig {
            style: DirStyle::Fish,
            max_depth: None,
        };

        let cases = [
            ("/home/user", "~"),
            ("/home/user/GitHub/oxide-code", "~/G/oxide-code"),
            ("/home/user/.config/ox/themes", "~/.c/o/themes"),
            ("/var/log/ox/daemon", "/v/l/o/daemon"),
            ("/", "/"),
        ];

        for (cwd, expected) in cases {
            assert_eq!(
                format_dir(cwd, home, None, cfg, false).as_deref(),
                Some(expected),
                "cwd={cwd:?}"
            );
        }

        let depth_cfg = DirConfig {
            style: DirStyle::Fish,
            max_depth: Some(2),
        };
        assert_eq!(
            format_dir(
                "/home/user/GitHub/org/oxide-code",
                home,
                None,
                depth_cfg,
                false
            )
            .as_deref(),
            Some("…/o/oxide-code")
        );
        assert_eq!(
            format_dir(
                "/home/user/GitHub/org/oxide-code",
                home,
                None,
                depth_cfg,
                true
            )
            .as_deref(),
            Some(".../o/oxide-code")
        );
    }

    #[test]
    fn relative_to_git_formats_subpaths_and_falls_back_to_basename() {
        let home = Some(Path::new("/home/user"));
        let git_root = Some(Path::new("/home/user/src/oxide-code"));
        let cfg = DirConfig {
            style: DirStyle::RelativeToGit,
            max_depth: None,
        };

        assert_eq!(
            format_dir("/home/user/src/oxide-code", home, git_root, cfg, false).as_deref(),
            Some("oxide-code")
        );
        assert_eq!(
            format_dir(
                "/home/user/src/oxide-code/crates/ox-tui",
                home,
                git_root,
                cfg,
                false
            )
            .as_deref(),
            Some("oxide-code/crates/ox-tui")
        );
        assert_eq!(
            format_dir("/home/user/notes", home, None, cfg, false).as_deref(),
            Some("notes")
        );
        assert_eq!(
            format_dir("/home/user", home, None, cfg, false).as_deref(),
            Some("~")
        );

        let depth_cfg = DirConfig {
            style: DirStyle::RelativeToGit,
            max_depth: Some(2),
        };
        assert_eq!(
            format_dir(
                "/home/user/src/oxide-code/crates/ox-tui/src",
                home,
                git_root,
                depth_cfg,
                false
            )
            .as_deref(),
            Some("…/ox-tui/src")
        );
    }

    #[test]
    fn full_style_contracts_home_truncates_depth_and_sanitizes_control_bytes() {
        let home = Some(Path::new("/home/user"));
        let cfg = DirConfig {
            style: DirStyle::Full,
            max_depth: None,
        };
        assert_eq!(
            format_dir("/home/user/src/app", home, None, cfg, false).as_deref(),
            Some("~/src/app")
        );
        assert_eq!(
            format_dir("/var/lib/app", home, None, cfg, false).as_deref(),
            Some("/var/lib/app")
        );

        let depth_cfg = DirConfig {
            style: DirStyle::Full,
            max_depth: Some(3),
        };
        assert_eq!(
            format_dir("/home/user/a/b/c", home, None, depth_cfg, false).as_deref(),
            Some("…/a/b/c")
        );
        assert_eq!(
            format_dir("/home/user/a/b/c", home, None, depth_cfg, true).as_deref(),
            Some(".../a/b/c")
        );

        assert_eq!(
            format_dir(
                concat!("/tmp/\x1b[31m", "app\tdir\n"),
                None,
                None,
                DirConfig::default(),
                false
            )
            .as_deref(),
            Some("app dir")
        );
    }

    #[test]
    fn ignores_root_and_relative_home_while_keeping_literal_tilde_unprefixed() {
        let full_cfg = DirConfig {
            style: DirStyle::Full,
            max_depth: None,
        };
        let fish_cfg = DirConfig {
            style: DirStyle::Fish,
            max_depth: None,
        };

        assert_eq!(
            format_dir("/", Some(Path::new("/")), None, DirConfig::default(), false).as_deref(),
            Some("/")
        );
        assert_eq!(
            format_dir("/var/log", Some(Path::new("/")), None, full_cfg, false).as_deref(),
            Some("/var/log")
        );
        assert_eq!(
            format_dir("/var/log", Some(Path::new("/")), None, fish_cfg, false).as_deref(),
            Some("/v/log")
        );
        assert_eq!(
            format_dir(
                "rel/home/src",
                Some(Path::new("rel/home")),
                None,
                full_cfg,
                false
            )
            .as_deref(),
            Some("rel/home/src")
        );
        assert_eq!(
            format_dir("~", None, None, full_cfg, false).as_deref(),
            Some("~")
        );
        assert_eq!(
            format_dir("~/sub", None, None, full_cfg, false).as_deref(),
            Some("~/sub")
        );
        assert_eq!(
            format_dir("~", None, None, fish_cfg, false).as_deref(),
            Some("~")
        );
    }
}
