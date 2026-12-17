//! Deterministic path-based permission evaluation for `[file_edits]` (`edit` / `write`).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use globset::Glob;
use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision, PluginHookResult, SessionMode};
use serde_json::Value;

use crate::config::FileEditsConfig;

const FILE_EDIT_TOOLS: &[&str] = &["edit", "write"];
const MAX_SYMLINK_DEPTH: usize = 40;

/// Deterministic decision returned by [`CompiledFileEdits::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEditsDecision {
    /// Target path matched an `allow_paths` entry and no `deny_paths` entry.
    Allow {
        /// Human-readable reason naming the matched rule.
        reason: String,
    },
    /// Target path matched a `deny_paths` entry and requires explicit confirmation.
    Ask {
        /// Human-readable reason naming the matched deny pattern.
        reason: String,
    },
}

impl FileEditsDecision {
    /// Converts this decision into a [`PluginHookResult`] for `hook/invoke`.
    #[must_use]
    pub fn into_hook_result(self) -> PluginHookResult {
        let (decision, reason) = match self {
            Self::Allow { reason } => (PermissionDecision::Allow, reason),
            Self::Ask { reason } => (PermissionDecision::Ask, reason),
        };
        PluginHookResult {
            block: false,
            reason: None,
            system_message: None,
            hook_specific_output: Some(HookSpecificOutput {
                permission_decision: Some(decision),
                permission_decision_reason: Some(reason),
                ..HookSpecificOutput::default()
            }),
        }
    }
}

/// Validated, ready-to-evaluate `[file_edits]` policy.
#[derive(Debug, Clone)]
pub struct CompiledFileEdits {
    session_modes: Vec<SessionMode>,
    allow_paths: Vec<String>,
    deny_paths: Vec<String>,
}

impl CompiledFileEdits {
    /// Builds a compiled policy from a validated [`FileEditsConfig`] when enabled.
    #[must_use]
    pub fn from_config(config: &FileEditsConfig) -> Option<Self> {
        if !config.is_enabled() {
            return None;
        }
        Some(Self {
            session_modes: config.effective_session_modes(),
            allow_paths: config.effective_allow_paths(),
            deny_paths: config.effective_deny_paths(),
        })
    }

    /// Returns `true` when this policy covers [`SessionMode::Auto`].
    #[must_use]
    pub fn covers_auto_mode(&self) -> bool {
        self.session_modes.is_empty() || self.session_modes.contains(&SessionMode::Auto)
    }

    /// Evaluates a `PermissionRequest` hook for `edit` or `write` using process `HOME`.
    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: Option<&str>,
        session_mode: Option<SessionMode>,
        cwd: Option<&str>,
        tool_input: Option<&Value>,
    ) -> Option<FileEditsDecision> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.evaluate_with_home(tool_name, session_mode, cwd, tool_input, home.as_deref())
    }

    /// Evaluates a `PermissionRequest` hook for `edit` or `write` with an explicit home directory.
    #[must_use]
    pub fn evaluate_with_home(
        &self,
        tool_name: Option<&str>,
        session_mode: Option<SessionMode>,
        cwd: Option<&str>,
        tool_input: Option<&Value>,
        home: Option<&Path>,
    ) -> Option<FileEditsDecision> {
        let tool = tool_name?;
        if !FILE_EDIT_TOOLS.contains(&tool) {
            return None;
        }
        if !self.matches_session_mode(session_mode) {
            return None;
        }

        let raw_path = tool_input
            .and_then(|input| input.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())?;
        let cwd_str = cwd.map(str::trim).filter(|dir| !dir.is_empty())?;

        let canonical_cwd = canonicalize_best_effort(Path::new(cwd_str))?;
        let canonical_home = home.and_then(canonicalize_best_effort);
        let target = resolve_target_path(raw_path, &canonical_cwd, canonical_home.as_deref())?;

        for pattern in &self.deny_paths {
            if pattern_matches(pattern, &target, &canonical_cwd, canonical_home.as_deref()) {
                return Some(FileEditsDecision::Ask {
                    reason: format!("path matches [file_edits] deny_paths pattern `{pattern}`"),
                });
            }
        }

        for pattern in &self.allow_paths {
            if pattern_matches(pattern, &target, &canonical_cwd, canonical_home.as_deref()) {
                return Some(FileEditsDecision::Allow {
                    reason: format!("path matches [file_edits] allow_paths pattern `{pattern}`"),
                });
            }
        }

        None
    }

    fn matches_session_mode(&self, session_mode: Option<SessionMode>) -> bool {
        self.session_modes.is_empty()
            || session_mode.is_some_and(|mode| self.session_modes.contains(&mode))
    }
}

/// Returns `true` when `pattern` contains glob metacharacters (`*`, `?`, `[`, or `{`).
pub(crate) fn is_glob_pattern(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

/// Resolves a target `edit`/`write` path against `canonical_cwd` and optional `canonical_home`,
/// following symlinks (including broken symlinks) and normalizing `..` segments.
pub(crate) fn resolve_target_path(
    raw: &str,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
) -> Option<PathBuf> {
    let expanded = expand_tilde(raw, canonical_home)?;
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        canonical_cwd.join(expanded)
    };
    canonicalize_best_effort(&joined)
}

/// Resolves symlinks (including broken symlinks) and normalizes `.` / `..` components even when
/// trailing path segments do not yet exist on disk.
///
/// Returns `None` if symlink depth exceeds [`MAX_SYMLINK_DEPTH`] or reading a link fails.
pub(crate) fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    let mut pending: VecDeque<OwnedComponent> = VecDeque::new();
    push_components_back(&mut pending, path);

    let mut resolved = PathBuf::new();
    let mut symlink_hops = 0usize;

    while let Some(comp) = pending.pop_front() {
        match comp {
            OwnedComponent::Prefix(prefix) => resolved.push(prefix),
            OwnedComponent::RootDir => resolved.push(Component::RootDir.as_os_str()),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                resolved.pop();
            }
            OwnedComponent::Normal(seg) => {
                resolved.push(&seg);
                if let Ok(meta) = fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                {
                    symlink_hops += 1;
                    if symlink_hops > MAX_SYMLINK_DEPTH {
                        return None;
                    }
                    let link_target = fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    if link_target.is_absolute() {
                        resolved.clear();
                    }
                    push_components_front(&mut pending, &link_target);
                }
            }
        }
    }

    Some(resolved)
}

enum OwnedComponent {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

impl From<Component<'_>> for OwnedComponent {
    fn from(comp: Component<'_>) -> Self {
        match comp {
            Component::Prefix(p) => Self::Prefix(p.as_os_str().to_owned()),
            Component::RootDir => Self::RootDir,
            Component::CurDir => Self::CurDir,
            Component::ParentDir => Self::ParentDir,
            Component::Normal(seg) => Self::Normal(seg.to_owned()),
        }
    }
}

fn push_components_back(queue: &mut VecDeque<OwnedComponent>, path: &Path) {
    for comp in path.components() {
        queue.push_back(OwnedComponent::from(comp));
    }
}

fn push_components_front(queue: &mut VecDeque<OwnedComponent>, path: &Path) {
    let items: Vec<OwnedComponent> = path.components().map(OwnedComponent::from).collect();
    for comp in items.into_iter().rev() {
        queue.push_front(comp);
    }
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.map(|dir| dir.join(rest));
    }
    Some(PathBuf::from(raw))
}

fn expand_pattern_prefix(
    pattern: &str,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
) -> Option<String> {
    let cwd_str = canonical_cwd.to_string_lossy();
    if pattern == "$WORKSPACE" {
        return Some(cwd_str.into_owned());
    }
    if let Some(rest) = pattern.strip_prefix("$WORKSPACE/") {
        return Some(format!("{cwd_str}/{rest}"));
    }
    if pattern == "~" {
        return canonical_home.map(|dir| dir.to_string_lossy().into_owned());
    }
    if let Some(rest) = pattern.strip_prefix("~/") {
        return canonical_home.map(|dir| format!("{}/{rest}", dir.to_string_lossy()));
    }
    Some(pattern.to_owned())
}

fn pattern_matches(
    pattern: &str,
    canonical_target: &Path,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
) -> bool {
    if pattern == "*" {
        return true;
    }

    let Some(expanded) = expand_pattern_prefix(pattern, canonical_cwd, canonical_home) else {
        return false;
    };

    if is_glob_pattern(&expanded) {
        let glob_str = if Path::new(&expanded).is_absolute() || expanded.starts_with("**/") {
            expanded
        } else {
            format!("{}/{expanded}", canonical_cwd.to_string_lossy())
        };
        let Ok(glob) = Glob::new(&glob_str) else {
            return false;
        };
        return glob.compile_matcher().is_match(canonical_target);
    }

    let expanded_path = Path::new(&expanded);
    let joined = if expanded_path.is_absolute() {
        expanded_path.to_path_buf()
    } else {
        canonical_cwd.join(expanded_path)
    };
    let Some(canonical_root) = canonicalize_best_effort(&joined) else {
        return false;
    };
    canonical_target.starts_with(&canonical_root)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use ox_protocol::plugin::SessionMode;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{CompiledFileEdits, FileEditsDecision};
    use crate::config::FileEditsConfig;

    fn enabled_default() -> CompiledFileEdits {
        CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy")
    }

    #[test]
    fn allows_in_workspace_edit_and_write_and_falls_through_outside() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");
        fs::create_dir_all(workspace.join("src")).expect("create src");
        fs::create_dir_all(&outside).expect("create outside");
        fs::write(workspace.join("src/lib.rs"), "").expect("write lib.rs");

        let policy = enabled_default();
        let cwd = workspace.to_string_lossy();

        for (label, tool, path) in [
            ("relative existing edit", "edit", "src/lib.rs".to_owned()),
            (
                "relative new nested write",
                "write",
                "src/new/mod.rs".to_owned(),
            ),
            (
                "absolute in-workspace edit",
                "edit",
                workspace.join("src/lib.rs").to_string_lossy().into_owned(),
            ),
        ] {
            let decision = policy.evaluate_with_home(
                Some(tool),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                None,
            );
            assert!(
                matches!(decision, Some(FileEditsDecision::Allow { .. })),
                "case `{label}` expected Allow, got {decision:?}"
            );
        }

        let out_decision = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": outside.join("note.txt").to_string_lossy() })),
            None,
        );
        assert_eq!(
            out_decision, None,
            "out-of-workspace path should fall through"
        );

        let bash_decision = policy.evaluate_with_home(
            Some("bash"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": "src/lib.rs" })),
            None,
        );
        assert_eq!(
            bash_decision, None,
            "non-file-edit tool should fall through"
        );
    }

    #[test]
    fn blocks_dotdot_and_symlink_escapes_outside_workspace() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&outside).expect("create outside");
        fs::write(outside.join("secret.txt"), "secret").expect("write secret");

        symlink(&outside, workspace.join("escape_dir")).expect("symlink dir");
        symlink(outside.join("secret.txt"), workspace.join("escape_file")).expect("symlink file");
        symlink(
            outside.join("broken_target.txt"),
            workspace.join("broken_escape"),
        )
        .expect("broken symlink");

        let policy = enabled_default();
        let cwd = workspace.to_string_lossy();

        for (label, path) in [
            ("dotdot escape", "../outside/secret.txt"),
            (
                "dotdot via nonexistent dir",
                "nonexistent/../../outside/secret.txt",
            ),
            ("symlink dir escape", "escape_dir/new_file.txt"),
            ("symlink file escape", "escape_file"),
            ("broken symlink escape", "broken_escape"),
            (
                "dotdot into symlink escape",
                "nonexistent/../escape_dir/new.txt",
            ),
        ] {
            let decision = policy.evaluate_with_home(
                Some("write"),
                Some(SessionMode::Manual),
                Some(&cwd),
                Some(&json!({ "path": path })),
                None,
            );
            assert_eq!(
                decision, None,
                "case `{label}` should NOT be auto-allowed, got {decision:?}"
            );
        }
    }

    #[test]
    fn deny_paths_take_precedence_over_workspace_and_wildcard_allow() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        fs::create_dir_all(workspace.join(".git/hooks")).expect("create hooks");
        fs::create_dir_all(workspace.join(".ox")).expect("create .ox");
        fs::create_dir_all(home.join(".ssh")).expect("create .ssh");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["*".to_owned()]),
            deny_paths_append: vec!["**/secrets/**".to_owned()],
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        for (label, path) in [
            ("git hooks", ".git/hooks/pre-commit"),
            ("project .ox", ".ox/guard.toml"),
            ("ssh key via tilde", "~/.ssh/id_ed25519"),
            ("appended deny pattern", "config/secrets/prod.env"),
        ] {
            let decision = policy.evaluate_with_home(
                Some("edit"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                Some(&home),
            );
            assert!(
                matches!(decision, Some(FileEditsDecision::Ask { .. })),
                "case `{label}` expected Ask, got {decision:?}"
            );
        }

        let external_allowed = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": root.path().join("elsewhere/ok.txt").to_string_lossy() })),
            Some(&home),
        );
        assert!(
            matches!(external_allowed, Some(FileEditsDecision::Allow { .. })),
            "wildcard allow should permit non-denied external path"
        );
    }

    #[test]
    fn explicit_allow_paths_append_permits_extra_directory_and_respects_session_modes() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let shared = root.path().join("shared");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&shared).expect("create shared");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            session_modes: Some(vec![SessionMode::Auto]),
            allow_paths_append: vec!["../shared".to_owned()],
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        let auto_shared = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": shared.join("api.rs").to_string_lossy() })),
            None,
        );
        assert!(matches!(auto_shared, Some(FileEditsDecision::Allow { .. })));

        let manual_shared = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Manual),
            Some(&cwd),
            Some(&json!({ "path": shared.join("api.rs").to_string_lossy() })),
            None,
        );
        assert_eq!(
            manual_shared, None,
            "auto-only session_modes should not match Manual"
        );
    }
}
