//! Background task notification and cancellation wire DTOs for the plugin protocol.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Plugin notification method emitted when a background task starts.
pub const METHOD_TASK_STARTED: &str = "task/started";

/// Plugin notification method emitted when a background task produces output.
pub const METHOD_TASK_OUTPUT: &str = "task/output";

/// Plugin notification method emitted when a background task finishes.
pub const METHOD_TASK_FINISHED: &str = "task/finished";

/// Host request method sent to cancel an active background task.
pub const METHOD_TASK_CANCEL: &str = "task/cancel";

/// Host request method sent to promote an in-flight foreground `tool/call` to a background task.
pub const METHOD_TASK_DETACH: &str = "task/detach";

/// Parameters for the `task/started` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskStartedParams {
    /// Plugin-local unique identifier for the background task.
    pub task_id: String,
    /// Short task kind identifier (for example `"bash"`).
    pub kind: String,
    /// Concise display label for the task.
    pub label: String,
    /// Optional human-readable description of the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional path to the task's log or output file on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<PathBuf>,
    /// Optional identifier of the agent that started the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Output stream identifier for `task/output` notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TaskOutputStream {
    /// Standard output stream.
    Stdout,
    /// Standard error stream.
    Stderr,
}

/// Parameters for the `task/output` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskOutputParams {
    /// Plugin-local identifier of the background task.
    pub task_id: String,
    /// Stream from which the chunk originated.
    pub stream: TaskOutputStream,
    /// Incremental UTF-8 output chunk.
    pub chunk: String,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Terminal state reported by a `task/finished` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TaskFinalState {
    /// Task exited successfully.
    Completed,
    /// Task exited with an error or non-zero status.
    Failed,
    /// Task was cancelled before completion.
    Cancelled,
}

/// Parameters for the `task/finished` plugin notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskFinishedParams {
    /// Plugin-local identifier of the background task.
    pub task_id: String,
    /// Terminal state of the task.
    pub state: TaskFinalState,
    /// Optional process exit code when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Optional short summary of the task outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Parameters for the `task/cancel` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelParams {
    /// Plugin-local identifier of the background task to cancel.
    pub task_id: String,
    /// Optional session identifier for routing in multi-session hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result returned by a plugin in response to `task/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelResult {
    /// Whether an active task with the given identifier was found and cancelled.
    pub cancelled: bool,
}

/// Parameters for the `task/detach` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskDetachParams {
    /// JSON-RPC request `id` of the in-flight `tool/call` to promote to background execution.
    pub request_id: Value,
}

/// Result returned by a plugin in response to `task/detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskDetachResult {
    /// Whether the in-flight `tool/call` was found and signaled to promote to the background.
    pub detached: bool,
}
