//! Wire-neutral OS sandbox policy specification shared between host and plugins.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
}
