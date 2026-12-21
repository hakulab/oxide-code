//! Background task notification and cancellation wire DTOs for the plugin protocol.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Plugin notification method emitted when a background task starts.
pub const METHOD_TASK_STARTED: &str = "task/started";

/// Plugin notification method emitted when a background task produces output.
pub const METHOD_TASK_OUTPUT: &str = "task/output";

/// Plugin notification method emitted when a background task finishes.
pub const METHOD_TASK_FINISHED: &str = "task/finished";

/// Host request method sent to cancel an active background task.
pub const METHOD_TASK_CANCEL: &str = "task/cancel";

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
}

/// Parameters for the `task/cancel` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelParams {
    /// Plugin-local identifier of the background task to cancel.
    pub task_id: String,
}

/// Result returned by a plugin in response to `task/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TaskCancelResult {
    /// Whether an active task with the given identifier was found and cancelled.
    pub cancelled: bool,
}
