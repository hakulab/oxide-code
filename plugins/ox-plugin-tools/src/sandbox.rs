//! Sandbox policy enforcement for built-in file tools and `bash` subprocesses.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use ox_protocol::sandbox::SandboxSpec;
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

use crate::ToolError;

/// Typed configuration payload delivered to `ox-plugin-tools` in `initialize.params.config`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ToolsPluginConfig {
    pub(crate) sandbox: Option<SandboxSpec>,
    pub(crate) ox_bin: Option<PathBuf>,
}

/// Active sandbox runtime shared across tool invocations in the plugin server.
#[derive(Debug)]
pub(crate) struct SandboxRuntime {
    spec: SandboxSpec,
    ox_bin: Option<PathBuf>,
}

impl SandboxRuntime {
    /// Creates a [`SandboxRuntime`] from a resolved [`SandboxSpec`] and optional `ox` executable
    /// path.
    pub(crate) fn new(spec: SandboxSpec, ox_bin: Option<PathBuf>) -> Self {
        Self { spec, ox_bin }
    }

    /// Parses [`ToolsPluginConfig`] from `initialize.params.config`, returning `Ok(None)` when
    /// no sandbox specification is configured.
    pub(crate) fn from_config_value(value: Value) -> Result<Option<Arc<Self>>, String> {
        if value.is_null() {
            return Ok(None);
        }
        let parsed: ToolsPluginConfig =
            serde_json::from_value(value).map_err(|err| format!("invalid tools config: {err}"))?;
        Ok(parsed
            .sandbox
            .map(|spec| Arc::new(Self::new(spec, parsed.ox_bin))))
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
            .any(|ro| canonical.starts_with(ro))
        {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': path is inside read_only_subpaths"
            )));
        }
        if !self
            .spec
            .writable_roots
            .iter()
            .any(|root| canonical.starts_with(root))
        {
            return Err(ToolError::PreconditionFailed(format!(
                "sandbox blocked write to '{display_path}': path is outside writable_roots"
            )));
        }
        Ok(())
    }

    /// Builds a sandboxed `sh -c` [`Command`] rooted at `cwd`.
    ///
    /// Does not modify `.stdin(...)` on the returned [`Command`], because Linux passes the
    /// serialized [`SandboxSpec`] over fd `0` to the `ox --sandbox-exec` trampoline.
    pub(crate) fn build_bash_command(
        &self,
        command: &str,
        cwd: &Path,
        session_id: Option<&str>,
    ) -> Result<Command, ToolError> {
        let ox_bin = self.ox_bin.as_deref().unwrap_or_else(|| Path::new("ox"));
        let mut cmd = ox_sys::sandbox::build_sandboxed_command(
            &self.spec,
            ox_bin,
            "sh",
            &["-c", command],
            cwd,
        )
        .map_err(|err| {
            if err.kind() == ErrorKind::Unsupported {
                ToolError::PreconditionFailed(format!("OS sandbox unavailable: {err}"))
            } else {
                ToolError::Io(err)
            }
        })?;
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("EDITOR", "true")
            .env("GIT_EDITOR", "true")
            .env("VISUAL", "true");
        if let Some(session_id) = session_id {
            cmd.env("OX_SESSION_ID", session_id);
        } else {
            cmd.env_remove("OX_SESSION_ID");
        }
        Ok(cmd)
    }

    fn is_canonical_read_denied(&self, canonical: &Path) -> bool {
        self.spec
            .deny_read_paths
            .iter()
            .any(|denied| canonical.starts_with(denied))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
    use serde_json::json;
    use tempfile::tempdir;

    use super::SandboxRuntime;
    use crate::ToolError;

    fn sample_spec(root: &std::path::Path) -> SandboxSpec {
        let canonical_root = fs::canonicalize(root).expect("canonical root");
        SandboxSpec {
            workdir: canonical_root.join("work"),
            writable_roots: vec![canonical_root.join("work")],
            read_only_subpaths: vec![canonical_root.join("work/.git/hooks")],
            deny_read_paths: vec![canonical_root.join("secrets")],
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        }
    }

    #[test]
    fn from_config_value_parses_null_valid_and_invalid_payloads() {
        assert!(
            SandboxRuntime::from_config_value(json!(null))
                .expect("null config")
                .is_none()
        );
        assert!(
            SandboxRuntime::from_config_value(json!({ "other_key": 123 }))
                .expect("config without sandbox")
                .is_none()
        );

        let dir = tempdir().expect("tempdir");
        let spec = sample_spec(dir.path());
        let parsed = SandboxRuntime::from_config_value(json!({
            "sandbox": spec,
            "ox_bin": "/usr/local/bin/ox",
            "extra_ignored": true,
        }))
        .expect("valid config")
        .expect("sandbox present");
        assert_eq!(
            parsed.ox_bin.as_deref(),
            Some(std::path::Path::new("/usr/local/bin/ox"))
        );

        assert!(SandboxRuntime::from_config_value(json!({ "sandbox": "not-an-object" })).is_err());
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

        // Read outside workdir is allowed unless in deny_read_paths; write outside is blocked.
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
}
