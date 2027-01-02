//! Sandbox policy enforcement for built-in file tools and `bash` subprocesses.

use std::env;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ox_protocol::sandbox::SandboxSpec;
use serde::Deserialize;
use tokio::process::Command;

use crate::ToolError;

const MAX_HINT_WRITABLE_ROOTS: usize = 6;

const SANDBOX_ERROR_PATTERNS: &[&str] = &[
    "permission denied",
    "operation not permitted",
    "read-only file system",
    "(os error 13)",
    "(os error 1)",
    "(os error 30)",
    "eacces",
    "eperm",
    "erofs",
];

const fn max_pattern_bytes(patterns: &[&str]) -> usize {
    let mut max = 1;
    let mut idx = 0;
    while idx < patterns.len() {
        let len = patterns[idx].len();
        if len > max {
            max = len;
        }
        idx += 1;
    }
    max
}

const MAX_DENIAL_PATTERN_BYTES: usize = max_pattern_bytes(SANDBOX_ERROR_PATTERNS);

/// Typed configuration payload delivered to `ox-plugin-tools` in `initialize.params.config`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ToolsPluginConfig {
    pub(crate) sandbox: Option<SandboxSpec>,
    pub(crate) ox_bin: Option<PathBuf>,
    pub(crate) max_concurrent_tasks: Option<usize>,
}

impl ToolsPluginConfig {
    /// Validates parsed [`ToolsPluginConfig`] constraints.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.max_concurrent_tasks == Some(0) {
            return Err("invalid tools config: max_concurrent_tasks must be at least 1".to_owned());
        }
        Ok(())
    }
}

/// Active sandbox runtime shared across tool invocations in the plugin server.
#[derive(Debug)]
pub(crate) struct SandboxRuntime {
    spec: SandboxSpec,
    ox_bin: Option<PathBuf>,
    case_insensitive: bool,
}

impl SandboxRuntime {
    /// Creates a [`SandboxRuntime`] from `spec` and an optional `ox` executable path.
    pub(crate) fn new(spec: SandboxSpec, ox_bin: Option<PathBuf>) -> Self {
        Self {
            spec,
            ox_bin,
            case_insensitive: cfg!(target_os = "macos"),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_case_insensitive(mut self, case_insensitive: bool) -> Self {
        self.case_insensitive = case_insensitive;
        self
    }

    /// Verifies that reading `path` is permitted when `enforce_file_tools` is enabled.
    ///
    /// Fails closed if `path` cannot be canonicalized (for example, on a symlink loop).
    pub(crate) fn check_read(&self, path: &Path, display_path: &str) -> Result<(), ToolError> {
        if !self.spec.enforce_file_tools {
            return Ok(());
        }
        let Some(canonical) = ox_sys::fs::canonicalize_best_effort(path) else {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked read of '{display_path}': could not resolve path"
            )));
        };
        if self.is_canonical_read_denied(&canonical) {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked read of '{display_path}': path is inside deny_read_paths"
            )));
        }
        Ok(())
    }

    /// Returns `true` when `path` is blocked from reading under `enforce_file_tools`, failing
    /// closed when canonicalization fails.
    pub(crate) fn is_read_denied(&self, path: &Path) -> bool {
        if !self.spec.enforce_file_tools || self.spec.deny_read_paths.is_empty() {
            return false;
        }
        let Some(canonical) = ox_sys::fs::canonicalize_best_effort(path) else {
            return true;
        };
        self.is_canonical_read_denied(&canonical)
    }

    /// Verifies that writing `path` is permitted when `enforce_file_tools` is enabled.
    ///
    /// Fails closed if `path` cannot be canonicalized, falls inside `deny_read_paths` or
    /// `read_only_subpaths`, or lies outside every `writable_roots` entry.
    pub(crate) fn check_write(&self, path: &Path, display_path: &str) -> Result<(), ToolError> {
        if !self.spec.enforce_file_tools {
            return Ok(());
        }
        let Some(canonical) = ox_sys::fs::canonicalize_best_effort(path) else {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': could not resolve path"
            )));
        };
        if self.is_canonical_read_denied(&canonical) {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': path is inside deny_read_paths"
            )));
        }
        if self
            .spec
            .read_only_subpaths
            .iter()
            .any(|ro| self.path_starts_with(&canonical, ro))
        {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': path is inside read_only_subpaths"
            )));
        }
        if !self
            .spec
            .writable_roots
            .iter()
            .any(|root| self.path_starts_with(&canonical, root))
        {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': path is outside writable_roots"
            )));
        }
        Ok(())
    }

    /// Builds a sandboxed `sh -c` [`Command`] rooted at `cwd`.
    ///
    /// Callers must not overwrite `.stdin(...)` on the returned [`Command`], because Linux passes
    /// the serialized [`SandboxSpec`] over fd `0` to the `ox --sandbox-exec` trampoline.
    pub(crate) fn build_bash_command(
        &self,
        command: &str,
        cwd: &Path,
    ) -> Result<Command, ToolError> {
        let ox_bin = self.ox_bin.as_deref().unwrap_or_else(|| Path::new("ox"));
        ox_sys::sandbox::build_sandboxed_command(&self.spec, ox_bin, "sh", &["-c", command], cwd)
            .map_err(|err| {
                if err.kind() == ErrorKind::Unsupported {
                    ToolError::PreconditionFailed(format!("OS sandbox unavailable: {err}"))
                } else {
                    ToolError::Io(err)
                }
            })
    }

    /// Returns a home-redacted diagnostic hint when a failed sandboxed `bash` command reports a
    /// permission or read-only filesystem error.
    pub(crate) fn bash_failure_hint(&self, stdout: &str, stderr: &str) -> Option<String> {
        (looks_like_sandbox_denial(stderr) || looks_like_sandbox_denial(stdout))
            .then(|| self.bash_denial_hint())
    }

    pub(crate) fn bash_denial_hint(&self) -> String {
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        self.bash_denial_hint_with_home(home.as_deref())
    }

    fn bash_denial_hint_with_home(&self, home: Option<&Path>) -> String {
        let canonical_home = home.map(|dir| {
            ox_sys::fs::canonicalize_best_effort(dir).unwrap_or_else(|| dir.to_path_buf())
        });
        let backend = ox_sys::sandbox::active_backend_label(self.spec.linux_backend);
        let roots =
            format_hint_writable_roots(&self.spec.writable_roots, canonical_home.as_deref());
        format!(
            "Command ran inside the {backend} sandbox (writable roots: {roots}). If this failed due to sandbox write restrictions, add a narrow directory to [sandbox].writable_paths in config.toml, or retry once with sandbox: false and a reason."
        )
    }

    fn is_canonical_read_denied(&self, canonical: &Path) -> bool {
        self.spec
            .deny_read_paths
            .iter()
            .any(|denied| self.path_starts_with(canonical, denied))
    }

    fn path_starts_with(&self, path: &Path, prefix: &Path) -> bool {
        if self.case_insensitive {
            ox_sys::fs::path_starts_with_case_insensitive(path, prefix)
        } else {
            path.starts_with(prefix)
        }
    }
}

/// Keeps a denial match even after the task output tail rolls over.
#[derive(Debug, Default)]
pub(crate) struct DenialDetector {
    overlap: Vec<u8>,
    matched: bool,
}

impl DenialDetector {
    pub(crate) fn observe(&mut self, chunk: &[u8]) {
        if self.matched {
            return;
        }
        self.overlap.extend_from_slice(chunk);
        self.matched = looks_like_sandbox_denial(&String::from_utf8_lossy(&self.overlap));
        // A pattern can straddle the foreground handoff or any two stream reads.
        let discard = self
            .overlap
            .len()
            .saturating_sub(MAX_DENIAL_PATTERN_BYTES - 1);
        self.overlap.drain(..discard);
    }

    pub(crate) fn matched(&self) -> bool {
        self.matched
    }
}

fn looks_like_sandbox_denial(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    SANDBOX_ERROR_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

fn format_hint_writable_roots(roots: &[PathBuf], home: Option<&Path>) -> String {
    if roots.is_empty() {
        return "(none)".to_owned();
    }
    let mut formatted: Vec<String> = roots
        .iter()
        .take(MAX_HINT_WRITABLE_ROOTS)
        .map(|root| ox_sys::fs::collapse_tilde(root, home).display().to_string())
        .collect();
    if let Some(remaining) = roots.len().checked_sub(MAX_HINT_WRITABLE_ROOTS)
        && remaining > 0
    {
        formatted.push(format!("+{remaining} more"));
    }
    formatted.join(", ")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use ox_jsonrpc::parse_optional_params;
    use ox_protocol::plugin::InitializeParams;
    use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{SandboxRuntime, ToolsPluginConfig};
    use crate::ToolError;

    #[test]
    fn initialize_params_parses_null_valid_and_invalid_tools_config() {
        let parse = |config: serde_json::Value| -> Result<ToolsPluginConfig, String> {
            let init: InitializeParams<Option<ToolsPluginConfig>> =
                parse_optional_params("initialize", json!({ "config": config }))
                    .map_err(|err| err.message)?;
            let cfg = init.config.unwrap_or_default();
            cfg.validate()?;
            Ok(cfg)
        };

        let null_cfg = parse(json!(null)).expect("null config");
        assert!(null_cfg.sandbox.is_none());
        assert_eq!(null_cfg.max_concurrent_tasks, None);

        let other_cfg = parse(json!({ "other_key": 123 })).expect("config without sandbox");
        assert!(other_cfg.sandbox.is_none());
        assert_eq!(other_cfg.max_concurrent_tasks, None);

        let dir = tempdir().expect("tempdir");
        let spec = sample_spec(dir.path());
        let parsed = parse(json!({
            "sandbox": spec,
            "ox_bin": "/usr/local/bin/ox",
            "max_concurrent_tasks": 4,
            "extra_ignored": true,
        }))
        .expect("valid config");
        assert!(parsed.sandbox.is_some());
        assert_eq!(
            parsed.ox_bin.as_deref(),
            Some(std::path::Path::new("/usr/local/bin/ox"))
        );
        assert_eq!(parsed.max_concurrent_tasks, Some(4));

        assert!(parse(json!({ "sandbox": "not-an-object" })).is_err());
        assert!(
            parse(json!({ "max_concurrent_tasks": 0 }))
                .expect_err("zero cap must fail")
                .contains("max_concurrent_tasks must be at least 1")
        );
    }

    #[test]
    fn check_read_and_check_write_enforce_boundaries_and_fail_closed_on_symlink_loop() {
        let dir = tempdir().expect("tempdir");
        let work = dir.path().join("work");
        let hooks = work.join(".git/hooks");
        let secrets = dir.path().join("secrets");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&hooks).expect("create hooks");
        fs::create_dir_all(&secrets).expect("create secrets");
        fs::create_dir_all(&outside).expect("create outside");

        let runtime = SandboxRuntime::new(sample_spec(dir.path()), None);

        // Allowed read and write inside workdir.
        runtime
            .check_read(&work.join("src.rs"), "src.rs")
            .expect("read inside workdir");
        runtime
            .check_write(&work.join("src.rs"), "src.rs")
            .expect("write inside workdir");
        assert!(!runtime.is_read_denied(&work.join("src.rs")));

        // Reads outside workdir succeed unless denied, while writes outside writable_roots fail.
        runtime
            .check_read(&outside.join("readme.txt"), "outside/readme.txt")
            .expect("read outside workdir");
        let outside_write = runtime
            .check_write(&outside.join("escape.txt"), "outside/escape.txt")
            .expect_err("write outside writable_roots blocked");
        assert!(matches!(outside_write, ToolError::PreconditionFailed(_)));

        // Read-only subpath allows reads and blocks writes.
        runtime
            .check_read(&hooks.join("pre-commit"), ".git/hooks/pre-commit")
            .expect("read protected subpath");
        let ro_write = runtime
            .check_write(&hooks.join("pre-commit"), ".git/hooks/pre-commit")
            .expect_err("write inside read_only_subpaths blocked");
        assert!(matches!(ro_write, ToolError::PreconditionFailed(_)));

        // Denied read path blocks both reads and writes (including through symlinks).
        let secret_file = secrets.join("id_ed25519");
        let secret_link = work.join("link-to-secret");
        symlink(&secret_file, &secret_link).expect("create secret symlink");
        assert!(runtime.is_read_denied(&secret_file));
        assert!(runtime.is_read_denied(&secret_link));
        assert!(matches!(
            runtime.check_read(&secret_link, "link-to-secret"),
            Err(ToolError::PreconditionFailed(_))
        ));
        assert!(matches!(
            runtime.check_write(&secret_link, "link-to-secret"),
            Err(ToolError::PreconditionFailed(_))
        ));

        // Symlink loop fails closed for both read and write.
        let loop_a = work.join("loop_a");
        let loop_b = work.join("loop_b");
        symlink(&loop_b, &loop_a).expect("create loop_a");
        symlink(&loop_a, &loop_b).expect("create loop_b");
        assert!(runtime.is_read_denied(&loop_a));
        assert!(matches!(
            runtime.check_read(&loop_a, "loop_a"),
            Err(ToolError::PreconditionFailed(_))
        ));
        assert!(matches!(
            runtime.check_write(&loop_a, "loop_a"),
            Err(ToolError::PreconditionFailed(_))
        ));

        // When enforce_file_tools is false, all checks pass.
        let mut disabled_spec = sample_spec(dir.path());
        disabled_spec.enforce_file_tools = false;
        let disabled = SandboxRuntime::new(disabled_spec, None);
        assert!(!disabled.is_read_denied(&secret_file));
        disabled
            .check_read(&secret_file, "secrets/id_ed25519")
            .expect("read allowed when enforce_file_tools is false");
        disabled
            .check_write(&outside.join("escape.txt"), "outside/escape.txt")
            .expect("write allowed when enforce_file_tools is false");
    }

    #[test]
    fn check_paths_match_case_insensitively_including_missing_subpaths() {
        let dir = tempdir().expect("tempdir");
        let work = dir.path().join("work");
        let hooks = work.join(".git/hooks");
        let secrets = dir.path().join("secrets");
        fs::create_dir_all(&hooks).expect("create hooks");
        fs::create_dir_all(&secrets).expect("create secrets");

        let runtime =
            SandboxRuntime::new(sample_spec(dir.path()), None).with_case_insensitive(true);

        let git_err = runtime
            .check_write(&work.join(".GIT/hooks/pre-commit"), ".GIT/hooks/pre-commit")
            .expect_err("case-mismatched .git/hooks write must fail");
        assert!(
            matches!(git_err, ToolError::PreconditionFailed(ref msg) if msg.contains("read_only_subpaths")),
            "expected read_only_subpaths error, got {git_err:?}"
        );

        let ox_err = runtime
            .check_write(&work.join(".OX/config.toml"), ".OX/config.toml")
            .expect_err("case-mismatched missing .ox write must fail");
        assert!(
            matches!(ox_err, ToolError::PreconditionFailed(ref msg) if msg.contains("read_only_subpaths")),
            "expected read_only_subpaths error, got {ox_err:?}"
        );

        let secret_err = runtime
            .check_read(&dir.path().join("SECRETS/id_ed25519"), "SECRETS/id_ed25519")
            .expect_err("case-mismatched deny_read_paths read must fail");
        assert!(
            matches!(secret_err, ToolError::PreconditionFailed(ref msg) if msg.contains("deny_read_paths")),
            "expected deny_read_paths error, got {secret_err:?}"
        );

        runtime
            .check_write(&dir.path().join("WORK/src.rs"), "WORK/src.rs")
            .expect("case-mismatched writable_roots write must be allowed");

        let case_sensitive =
            SandboxRuntime::new(sample_spec(dir.path()), None).with_case_insensitive(false);
        case_sensitive
            .check_write(&work.join(".OX/config.toml"), ".OX/config.toml")
            .expect("case-sensitive runtime must permit missing case-mismatched subpath");
    }

    #[test]
    fn build_bash_command_returns_sandbox_command_when_backend_available() {
        if matches!(
            ox_sys::sandbox::probe_backend().backend,
            ox_sys::sandbox::SandboxBackend::Unavailable { .. }
        ) {
            return;
        }
        let dir = tempdir().expect("tempdir");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).expect("create work");
        let runtime = SandboxRuntime::new(sample_spec(dir.path()), None);
        let cmd = runtime
            .build_bash_command("printf ok", &work)
            .expect("build sandboxed bash command");
        let program = cmd.as_std().get_program().to_string_lossy();
        assert_ne!(program, "sh", "sandboxed command must wrap sh");
    }

    #[test]
    fn bash_failure_hint_matches_sandbox_error_patterns_and_ignores_other_failures() {
        let dir = tempdir().expect("tempdir");
        let runtime = SandboxRuntime::new(sample_spec(dir.path()), None);

        let matching_cases = [
            (
                "stderr permission denied",
                "",
                "open failed: Permission Denied",
            ),
            (
                "stderr operation not permitted",
                "",
                "Operation not permitted",
            ),
            ("stderr read-only fs", "", "Read-only file system"),
            ("stderr os error 13", "", "Error: (os error 13)"),
            ("stderr os error 1", "", "Error: (os error 1)"),
            ("stderr os error 30", "", "Error: (os error 30)"),
            ("stdout eacces", "EACCES: cannot write", ""),
            ("stdout eperm", "syscall failed with EPERM", ""),
            ("stdout erofs", "EROFS while creating file", ""),
        ];

        for (label, stdout, stderr) in matching_cases {
            let hint = runtime
                .bash_failure_hint(stdout, stderr)
                .unwrap_or_else(|| panic!("expected hint for case `{label}`"));
            assert!(
                hint.contains("[sandbox].writable_paths"),
                "case `{label}` missing config guidance: {hint}"
            );
            assert!(
                hint.contains("sandbox: false"),
                "case `{label}` missing one-off override guidance: {hint}"
            );
        }

        let non_matching_cases = [
            ("empty output", "", ""),
            ("os error 10", "", "Error: (os error 10)"),
            ("os error 130", "", "Error: (os error 130)"),
            ("command not found", "", "sh: foo: command not found"),
            ("normal test failure", "assertion failed", "exit code 1"),
        ];

        for (label, stdout, stderr) in non_matching_cases {
            assert_eq!(
                runtime.bash_failure_hint(stdout, stderr),
                None,
                "case `{label}` should not trigger sandbox hint"
            );
        }
    }

    #[test]
    fn bash_failure_hint_redacts_home_and_caps_writable_roots() {
        let dir = tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let work = home.join("src/app");
        fs::create_dir_all(&work).expect("create work");
        let canonical_home = fs::canonicalize(&home).expect("canonical home");
        let canonical_work = fs::canonicalize(&work).expect("canonical work");

        let spec = SandboxSpec {
            workdir: canonical_work.clone(),
            writable_roots: vec![
                canonical_work,
                canonical_home.join(".local/share/agent-memory"),
                canonical_home.join(".cache"),
                std::path::PathBuf::from("/tmp"),
                std::path::PathBuf::from("/var/tmp/r1"),
                std::path::PathBuf::from("/var/tmp/r2"),
                std::path::PathBuf::from("/var/tmp/r3"),
                std::path::PathBuf::from("/var/tmp/r4"),
            ],
            read_only_subpaths: Vec::new(),
            deny_read_paths: Vec::new(),
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };
        let runtime = SandboxRuntime::new(spec, None);

        let hint = runtime.bash_denial_hint_with_home(Some(&home));

        assert!(
            hint.contains("~/src/app, ~/.local/share/agent-memory, ~/.cache, /tmp, /var/tmp/r1, /var/tmp/r2, +2 more"),
            "unexpected writable roots formatting: {hint}"
        );
        assert!(
            !hint.contains(&canonical_home.display().to_string()),
            "home path must be redacted to ~: {hint}"
        );
        assert!(
            !hint.contains("/var/tmp/r3"),
            "roots past cap must be elided: {hint}"
        );

        let empty_runtime = SandboxRuntime::new(
            SandboxSpec {
                writable_roots: Vec::new(),
                ..sample_spec(dir.path())
            },
            None,
        );
        let empty_hint = empty_runtime.bash_denial_hint_with_home(Some(&home));
        assert!(
            empty_hint.contains("writable roots: (none)"),
            "empty roots must render as (none): {empty_hint}"
        );

        let exact_cap_runtime = SandboxRuntime::new(
            SandboxSpec {
                writable_roots: (1..=super::MAX_HINT_WRITABLE_ROOTS)
                    .map(|idx| std::path::PathBuf::from(format!("/var/tmp/r{idx}")))
                    .collect(),
                ..sample_spec(dir.path())
            },
            None,
        );
        let exact_cap_hint = exact_cap_runtime.bash_denial_hint_with_home(Some(&home));
        assert!(
            exact_cap_hint.contains(
                "writable roots: /var/tmp/r1, /var/tmp/r2, /var/tmp/r3, /var/tmp/r4, /var/tmp/r5, /var/tmp/r6)"
            ),
            "exact cap roots must omit +N more suffix: {exact_cap_hint}"
        );
        assert!(
            !exact_cap_hint.contains("more"),
            "exact cap hint must not contain +0 more: {exact_cap_hint}"
        );
    }

    fn sample_spec(root: &std::path::Path) -> SandboxSpec {
        let canonical_root = fs::canonicalize(root).expect("canonical root");
        SandboxSpec {
            workdir: canonical_root.join("work"),
            writable_roots: vec![canonical_root.join("work")],
            read_only_subpaths: vec![
                canonical_root.join("work/.git/hooks"),
                canonical_root.join("work/.ox"),
            ],
            deny_read_paths: vec![canonical_root.join("secrets")],
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        }
    }
}
