//! Host-side [`PluginError`].

use ox_protocol::plugin::{AUTH_REQUIRED_ERROR_CODE, ProtocolVersionMismatch};
use thiserror::Error;

/// Errors produced while spawning or communicating with a plugin process.
#[derive(Debug, Error)]
pub enum PluginError {
    /// `PluginConfig::command` was empty.
    #[error("plugin command must contain at least an executable name")]
    EmptyCommand,
    /// Failed to spawn the plugin subprocess.
    #[error("failed to spawn plugin `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// I/O error on plugin stdin or stdout.
    #[error("plugin I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization error.
    #[error("plugin JSON error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Malformed or unexpected JSON-RPC message.
    #[error("plugin protocol error: {0}")]
    Protocol(String),
    /// Host and plugin could not agree on a shared protocol version.
    #[error("{0}")]
    IncompatibleProtocol(#[from] ProtocolVersionMismatch),
    /// JSON-RPC error response returned by the plugin.
    #[error("plugin RPC error ({code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// Plugin did not respond before the configured timeout elapsed.
    #[error("plugin request timed out after {0} ms")]
    Timeout(u64),
    /// Request was cancelled by the caller before the plugin responded.
    #[error("plugin request cancelled")]
    Cancelled,
    /// Plugin closed stdout before replying to an in-flight request.
    #[error("plugin process closed connection unexpectedly")]
    Closed,
    /// Plugin remained unavailable after repeated restart attempts.
    #[error(
        "plugin `{plugin}` is unavailable after {attempts} failed restart {} (run `/plugin reload` to retry): {last_error}",
        if *attempts == 1 { "attempt" } else { "attempts" }
    )]
    Unavailable {
        /// Plugin name.
        plugin: String,
        /// Number of consecutive failed restart attempts.
        attempts: usize,
        /// Error message from the most recent restart attempt.
        last_error: String,
    },
}

impl PluginError {
    /// Returns `true` when the plugin rejected the request with `AUTH_REQUIRED` (`-32010`).
    #[must_use]
    pub const fn is_auth_required(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: AUTH_REQUIRED_ERROR_CODE,
                ..
            }
        )
    }
}
