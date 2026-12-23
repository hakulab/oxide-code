//! Wire-neutral OS sandbox policy specification shared between host and plugins.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Linux OS sandbox backend selection mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum LinuxSandboxBackend {
    /// Prefer `bwrap` + Landlock when available, falling back to Landlock-only.
    #[default]
    Auto,
    /// Use Landlock and seccomp without `bwrap` mount namespace isolation.
    Landlock,
    /// Require `bwrap` + Landlock and fail closed when `bwrap` is unavailable.
    Bwrap,
}

impl LinuxSandboxBackend {
    /// Returns the canonical `snake_case` configuration name for this backend mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Landlock => "landlock",
            Self::Bwrap => "bwrap",
        }
    }
}

impl fmt::Display for LinuxSandboxBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved OS-level sandbox policy passed from the host to sandbox executors and plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SandboxSpec {
    /// Canonicalized workspace root directory.
    pub workdir: PathBuf,
    /// Absolute directory roots where subprocesses may create, modify, or delete files.
    pub writable_roots: Vec<PathBuf>,
    /// Subpaths inside writable roots that remain read-only (such as `.git/hooks`).
    pub read_only_subpaths: Vec<PathBuf>,
    /// Sensitive paths blocked from both reads and writes (such as `~/.ssh`).
    pub deny_read_paths: Vec<PathBuf>,
    /// Whether outbound network access is permitted inside the sandbox.
    pub allow_network: bool,
    /// Whether built-in file tools also enforce the sandbox path boundaries.
    pub enforce_file_tools: bool,
    /// Linux backend selection mode (ignored on non-Linux hosts).
    #[serde(default)]
    pub linux_backend: LinuxSandboxBackend,
}
