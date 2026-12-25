//! Deterministic path-based permission evaluation for `[file_edits]` (`edit` / `write`).

use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision, PluginHookResult, SessionMode};
use ox_sys::fs::{canonicalize_best_effort, expand_tilde, path_starts_with_case_insensitive};
use serde_json::Value;

use crate::config::FileEditsConfig;

const FILE_EDIT_TOOLS: &[&str] = &["edit", "write"];

/// Deterministic decision returned by [`CompiledFileEdits::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEditsDecision {
    /// Target path matched a `deny_paths` entry and is hard-denied.
    Deny {
        /// Human-readable reason naming the matched deny pattern.
        reason: String,
    },
    /// Target path matched an `ask_paths` entry and requires explicit confirmation.
    Ask {
        /// Human-readable reason naming the matched ask pattern.
        reason: String,
    },
    /// Target path matched an `allow_paths` entry and no `deny_paths` or `ask_paths` entry.
    Allow {
        /// Human-readable reason naming the matched allow pattern.
        reason: String,
    },
}

impl FileEditsDecision {
    /// Converts this decision into a [`PluginHookResult`] for `hook/invoke`.
    #[must_use]
    pub fn into_hook_result(self) -> PluginHookResult {
        let (decision, reason) = match self {
            Self::Deny { reason } => (PermissionDecision::Deny, reason),
            Self::Ask { reason } => (PermissionDecision::Ask, reason),
            Self::Allow { reason } => (PermissionDecision::Allow, reason),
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
    overlay_allow_paths: Vec<String>,
    ask_paths: Vec<String>,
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
            allow_paths: config
                .effective_global_allow_paths()
                .into_iter()
                .map(|pattern| pattern.trim().to_owned())
                .collect(),
            overlay_allow_paths: config
                .overlay_allow_paths
                .iter()
                .map(|pattern| pattern.trim().to_owned())
                .collect(),
            ask_paths: config
                .effective_ask_paths()
                .into_iter()
                .map(|pattern| pattern.trim().to_owned())
                .collect(),
            deny_paths: config
                .effective_deny_paths()
                .into_iter()
                .map(|pattern| pattern.trim().to_owned())
                .collect(),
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
        self.evaluate_inner(
            tool_name,
            session_mode,
            cwd,
            tool_input,
            home,
            cfg!(target_os = "macos"),
        )
    }

    fn evaluate_inner(
        &self,
        tool_name: Option<&str>,
        session_mode: Option<SessionMode>,
        cwd: Option<&str>,
        tool_input: Option<&Value>,
        home: Option<&Path>,
        protected_case_insensitive: bool,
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
            .filter(|path| !path.trim().is_empty())?;
        let cwd_str = cwd.filter(|dir| !dir.trim().is_empty())?;

        let canonical_cwd = canonicalize_best_effort(Path::new(cwd_str))?;
        let canonical_home = home
            .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
            .and_then(canonicalize_best_effort);
        let target = canonicalize_best_effort(&canonical_cwd.join(raw_path))?;

        for pattern in &self.deny_paths {
            if pattern_matches(
                pattern,
                &target,
                &canonical_cwd,
                canonical_home.as_deref(),
                protected_case_insensitive,
            ) {
                return Some(FileEditsDecision::Deny {
                    reason: format!("path matches [file_edits] deny_paths pattern `{pattern}`"),
                });
            }
        }

        for pattern in &self.ask_paths {
            if pattern_matches(
                pattern,
                &target,
                &canonical_cwd,
                canonical_home.as_deref(),
                protected_case_insensitive,
            ) {
                return Some(FileEditsDecision::Ask {
                    reason: format!("path matches [file_edits] ask_paths pattern `{pattern}`"),
                });
            }
        }

        for pattern in &self.allow_paths {
            if pattern_matches(
                pattern,
                &target,
                &canonical_cwd,
                canonical_home.as_deref(),
                false,
            ) {
                return Some(FileEditsDecision::Allow {
                    reason: format!("path matches [file_edits] allow_paths pattern `{pattern}`"),
                });
            }
        }

        for pattern in &self.overlay_allow_paths {
            if overlay_pattern_matches(
                pattern,
                &target,
                &canonical_cwd,
                canonical_home.as_deref(),
                protected_case_insensitive,
            ) {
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

fn pattern_matches(
    pattern: &str,
    canonical_target: &Path,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
    case_insensitive: bool,
) -> bool {
    if pattern == "*" {
        return true;
    }

    if is_glob_pattern(pattern) {
        let Some(glob_str) = build_canonical_glob(pattern, canonical_cwd, canonical_home) else {
            return false;
        };
        let Ok(glob) = GlobBuilder::new(&glob_str)
            .literal_separator(true)
            .backslash_escape(true)
            .case_insensitive(case_insensitive)
            .build()
        else {
            return false;
        };
        return glob.compile_matcher().is_match(canonical_target);
    }

    let Some(canonical_root) = resolve_pattern_root(pattern, canonical_cwd, canonical_home) else {
        return false;
    };
    path_starts_with(canonical_target, &canonical_root, case_insensitive)
}

fn overlay_pattern_matches(
    pattern: &str,
    canonical_target: &Path,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
    case_insensitive: bool,
) -> bool {
    if pattern == "*" || !path_starts_with(canonical_target, canonical_cwd, case_insensitive) {
        return false;
    }

    if is_glob_pattern(pattern) {
        let (static_prefix, glob_suffix) = split_glob_prefix(pattern);
        if let Some(prefix) = static_prefix {
            let Some(canonical_prefix) =
                resolve_pattern_root(prefix, canonical_cwd, canonical_home)
            else {
                return false;
            };
            if !path_starts_with(&canonical_prefix, canonical_cwd, case_insensitive) {
                return false;
            }
        } else if glob_suffix.starts_with("**/") {
            return false;
        }
        return pattern_matches(
            pattern,
            canonical_target,
            canonical_cwd,
            canonical_home,
            false,
        );
    }

    let Some(canonical_root) = resolve_pattern_root(pattern, canonical_cwd, canonical_home) else {
        return false;
    };
    path_starts_with(&canonical_root, canonical_cwd, case_insensitive)
        && canonical_target.starts_with(&canonical_root)
}

fn path_starts_with(path: &Path, root: &Path, case_insensitive: bool) -> bool {
    if case_insensitive {
        path_starts_with_case_insensitive(path, root)
    } else {
        path.starts_with(root)
    }
}

/// Returns `true` when `pattern` contains glob metacharacters (`*`, `?`, `[`, or `{`).
pub(crate) fn is_glob_pattern(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

fn build_canonical_glob(
    pattern: &str,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
) -> Option<String> {
    let (static_prefix, glob_suffix) = split_glob_prefix(pattern);

    match static_prefix {
        Some(prefix) => {
            let canonical_prefix = resolve_pattern_root(prefix, canonical_cwd, canonical_home)?;
            let escaped_prefix = escape_glob_literal(&canonical_prefix.to_string_lossy());
            if escaped_prefix.ends_with('/') {
                Some(format!("{escaped_prefix}{glob_suffix}"))
            } else {
                Some(format!("{escaped_prefix}/{glob_suffix}"))
            }
        }
        None if glob_suffix.starts_with("**/") => Some(glob_suffix.to_owned()),
        None => {
            let escaped_cwd = escape_glob_literal(&canonical_cwd.to_string_lossy());
            if escaped_cwd.ends_with('/') {
                Some(format!("{escaped_cwd}{glob_suffix}"))
            } else {
                Some(format!("{escaped_cwd}/{glob_suffix}"))
            }
        }
    }
}

fn split_glob_prefix(pattern: &str) -> (Option<&str>, &str) {
    let mut offset = 0usize;
    let mut last_static_end: Option<usize> = None;

    for segment in pattern.split('/') {
        let seg_end = offset + segment.len();
        if is_glob_pattern(segment) {
            return match last_static_end {
                Some(0) => (Some("/"), &pattern[1..]),
                Some(end) => (Some(&pattern[..end]), &pattern[end + 1..]),
                None => (None, pattern),
            };
        }
        last_static_end = Some(seg_end);
        offset = seg_end + 1;
    }

    (Some(pattern), "")
}

fn resolve_pattern_root(
    raw: &str,
    canonical_cwd: &Path,
    canonical_home: Option<&Path>,
) -> Option<PathBuf> {
    let expanded = if raw == "$WORKSPACE" {
        canonical_cwd.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("$WORKSPACE/") {
        canonical_cwd.join(rest.trim_start_matches('/'))
    } else {
        expand_tilde(Path::new(raw), canonical_home)?
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        canonical_cwd.join(expanded)
    };
    canonicalize_best_effort(&joined)
}

fn escape_glob_literal(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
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
    fn precedence_is_deny_over_ask_over_allow() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        fs::create_dir_all(workspace.join(".git/hooks")).expect("create hooks");
        fs::create_dir_all(workspace.join(".ox")).expect("create .ox");
        fs::create_dir_all(home.join(".ssh")).expect("create .ssh");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["*".to_owned()]),
            ask_paths_append: vec!["$WORKSPACE/config/**".to_owned()],
            deny_paths: Some(vec![
                "**/secrets/**".to_owned(),
                "$WORKSPACE/config/secrets/**".to_owned(),
            ]),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        for (label, path) in [
            ("deny overrides ask and allow", "config/secrets/prod.env"),
            ("deny overrides wildcard allow", "deploy/secrets/key.pem"),
        ] {
            let decision = policy.evaluate_with_home(
                Some("edit"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                Some(&home),
            );
            assert!(
                matches!(decision, Some(FileEditsDecision::Deny { .. })),
                "case `{label}` expected Deny, got {decision:?}"
            );
            let hook_result = decision.expect("decision").into_hook_result();
            assert_eq!(
                hook_result
                    .hook_specific_output
                    .and_then(|out| out.permission_decision),
                Some(ox_protocol::plugin::PermissionDecision::Deny),
                "case `{label}` expected PermissionDecision::Deny"
            );
        }

        for (label, path) in [
            ("default ask git hooks", ".git/hooks/pre-commit"),
            ("default ask project .ox", ".ox/guard.toml"),
            ("default ask ssh key under home", "../home/.ssh/id_ed25519"),
            ("appended ask pattern", "config/app.toml"),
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
    fn case_insensitive_protected_paths_block_mixed_case_ask_and_deny() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&home).expect("create home");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["*".to_owned()]),
            deny_paths_append: vec!["$WORKSPACE/Secrets".to_owned()],
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        for (label, path) in [
            ("uppercase .OX", ".OX/guard.toml"),
            ("mixed-case .Git/Hooks", ".Git/Hooks/pre-commit"),
            ("uppercase home .SSH", "../home/.SSH/authorized_keys"),
        ] {
            let decision = policy.evaluate_inner(
                Some("edit"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                Some(&home),
                true,
            );
            assert!(
                matches!(decision, Some(FileEditsDecision::Ask { .. })),
                "case `{label}` expected Ask, got {decision:?}"
            );
        }

        let denied = policy.evaluate_inner(
            Some("edit"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": "secrets/token.txt" })),
            Some(&home),
            true,
        );
        assert!(
            matches!(denied, Some(FileEditsDecision::Deny { .. })),
            "lowercase literal deny dir expected Deny, got {denied:?}"
        );
    }

    #[test]
    fn handles_glob_metacharacters_in_workspace_and_home_paths() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("proj[1]");
        let home = root.path().join("home[2]");
        fs::create_dir_all(workspace.join("src")).expect("create src");
        fs::create_dir_all(home.join(".ssh")).expect("create .ssh");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["$WORKSPACE".to_owned()]),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        let in_ws = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": "src/main.rs" })),
            Some(&home),
        );
        assert!(matches!(in_ws, Some(FileEditsDecision::Allow { .. })));

        let ssh_ask = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": home.join(".ssh/id_ed25519").to_string_lossy() })),
            Some(&home),
        );
        assert!(matches!(ssh_ask, Some(FileEditsDecision::Ask { .. })));
    }

    #[test]
    fn tool_paths_keep_tilde_literal_and_patterns_normalize_repeated_slashes() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        fs::create_dir(&workspace).expect("create workspace");
        fs::create_dir(&home).expect("create home");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["$WORKSPACE//".to_owned()]),
            ask_paths: Some(vec!["$WORKSPACE/~/notes".to_owned()]),
            deny_paths: Some(vec!["~//notes".to_owned()]),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();
        let evaluate = |path: &str| {
            policy.evaluate_with_home(
                Some("write"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                Some(&home),
            )
        };

        assert!(matches!(
            evaluate("notes"),
            Some(FileEditsDecision::Allow { .. })
        ));
        assert!(matches!(
            evaluate("~/notes"),
            Some(FileEditsDecision::Ask { .. })
        ));
        assert_eq!(evaluate("../outside/notes"), None);
        assert!(matches!(
            evaluate("../home/notes"),
            Some(FileEditsDecision::Deny { .. })
        ));
    }

    #[test]
    fn canonicalizes_glob_prefixes_and_enforces_literal_separators() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let shared = root.path().join("shared");
        let linked = root.path().join("linked_shared");
        fs::create_dir_all(workspace.join("src/nested")).expect("create nested");
        fs::create_dir_all(&shared).expect("create shared");
        symlink(&shared, &linked).expect("symlink shared");

        let linked_str = linked.to_string_lossy();
        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec![
                "src/*.rs".to_owned(),
                "../shared/*.rs".to_owned(),
                format!("{linked_str}/**/*.toml"),
                "*.env".to_owned(),
                "/*.env".to_owned(),
            ]),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        let cases = [
            ("direct child glob", "src/lib.rs".to_owned(), true),
            (
                "single star does not cross slash",
                "src/nested/foo.rs".to_owned(),
                false,
            ),
            (
                "relative parent glob",
                shared.join("api.rs").to_string_lossy().into_owned(),
                true,
            ),
            (
                "symlinked double-star glob",
                shared.join("sub/cfg.toml").to_string_lossy().into_owned(),
                true,
            ),
            (
                "bare relative glob matches cwd",
                "prod.env".to_owned(),
                true,
            ),
            (
                "bare relative glob excludes other dir",
                shared.join("prod.env").to_string_lossy().into_owned(),
                false,
            ),
            (
                "root-anchored glob matches root",
                "/prod.env".to_owned(),
                true,
            ),
            (
                "root-anchored glob excludes nested dir",
                "/other/prod.env".to_owned(),
                false,
            ),
        ];

        for (label, path, expect_allow) in cases {
            let decision = policy.evaluate_with_home(
                Some("edit"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                None,
            );
            if expect_allow {
                assert!(
                    matches!(decision, Some(FileEditsDecision::Allow { .. })),
                    "case `{label}`: got {decision:?}"
                );
            } else {
                assert_eq!(decision, None, "case `{label}`");
            }
        }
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

    #[test]
    fn empty_or_relative_home_does_not_expand_tilde_against_cwd() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(workspace.join(".ssh")).expect("create workspace .ssh");

        let policy = CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["~/.ssh".to_owned()]),
            ask_paths: Some(Vec::new()),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        for (label, home) in [
            ("empty home", std::path::Path::new("")),
            ("relative home", std::path::Path::new("relative/home")),
        ] {
            let decision = policy.evaluate_with_home(
                Some("write"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": ".ssh/config" })),
                Some(home),
            );
            assert_eq!(
                decision, None,
                "case `{label}` must not expand tilde against cwd"
            );
        }
    }

    #[test]
    fn overlay_allow_paths_reject_symlink_escapes_to_outside_and_parent_dirs() {
        let root = TempDir::new().expect("temp root");
        let workspace = root.path().join("workspace");
        let outside = TempDir::new().expect("outside temp dir");
        fs::create_dir_all(workspace.join("src")).expect("create src");
        fs::create_dir_all(workspace.join("other")).expect("create other");
        fs::create_dir_all(workspace.join("generated")).expect("create generated");
        fs::write(outside.path().join("secret.txt"), "secret").expect("write secret");

        symlink(outside.path(), workspace.join("escape")).expect("symlink outside");
        symlink(root.path(), workspace.join("parent_link")).expect("symlink parent");

        let mut base = FileEditsConfig {
            enabled: Some(true),
            allow_paths: Some(vec!["$WORKSPACE/src".to_owned()]),
            ..FileEditsConfig::default()
        };
        base.merge_overlay(FileEditsConfig {
            allow_paths: Some(vec!["*".to_owned()]),
            allow_paths_append: vec![
                "escape".to_owned(),
                "escape/**".to_owned(),
                "parent_link".to_owned(),
                "parent_link/**".to_owned(),
                "generated/**".to_owned(),
            ],
            ..FileEditsConfig::default()
        });
        let policy = CompiledFileEdits::from_config(&base).expect("enabled policy");
        let cwd = workspace.to_string_lossy();

        for (label, path) in [
            ("symlink dir target", "escape/secret.txt".to_owned()),
            ("symlink new file", "escape/nested/new.txt".to_owned()),
            (
                "direct outside path",
                outside
                    .path()
                    .join("secret.txt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "parent symlink widening into restricted sibling dir",
                "other/unapproved.txt".to_owned(),
            ),
        ] {
            let decision = policy.evaluate_with_home(
                Some("write"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&json!({ "path": path })),
                None,
            );
            assert_eq!(
                decision, None,
                "case `{label}` must not be auto-allowed through overlay symlink"
            );
        }

        let allowed = policy.evaluate_with_home(
            Some("write"),
            Some(SessionMode::Auto),
            Some(&cwd),
            Some(&json!({ "path": "generated/types.rs" })),
            None,
        );
        assert!(matches!(allowed, Some(FileEditsDecision::Allow { .. })));
    }

    fn enabled_default() -> CompiledFileEdits {
        CompiledFileEdits::from_config(&FileEditsConfig {
            enabled: Some(true),
            ..FileEditsConfig::default()
        })
        .expect("enabled policy")
    }
}
