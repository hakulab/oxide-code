//! Core built-in tools, execution context, file drift tracking, and tool registry.

pub mod bash;
pub mod edit;
pub mod file_tracker;
pub mod read;
pub mod write;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::message::ToolSpec;

pub use bash::BashTool;
pub use edit::EditTool;
pub use file_tracker::{FileStamp, FileTracker};
pub use read::ReadTool;
pub use write::WriteTool;

/// Error returned when a tool cannot be resolved or executed.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Tool arguments failed deserialization or validation.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    /// Underlying filesystem or process I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Requested tool name is not registered.
    #[error("tool not found: {0}")]
    NotFound(String),

    /// A tool precondition failed (for example, read-before-edit or ambiguous match).
    #[error("{0}")]
    PreconditionFailed(String),

    /// Command execution exceeded its configured timeout.
    #[error("command timed out after {0} seconds")]
    Timeout(u64),
}

/// Output produced by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// Textual output returned to the model.
    pub content: String,
    /// Whether the tool invocation resulted in an error.
    pub is_error: bool,
}

impl ToolOutput {
    /// Creates a successful tool output.
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    /// Creates an error tool output.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// Shared execution context passed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory used to resolve relative paths and run commands.
    pub cwd: PathBuf,
    /// Shared tracker enforcing read-before-edit and external drift detection.
    pub file_tracker: Arc<FileTracker>,
}

impl ToolContext {
    /// Creates a new tool context rooted at `cwd` with a fresh [`FileTracker`].
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            file_tracker: Arc::new(FileTracker::new()),
        }
    }

    /// Resolves `path` against `self.cwd` when relative, or returns it as-is when absolute.
    pub fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }
}

/// Maximum tool output size in bytes before truncation.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Suffix appended when tool output exceeds [`MAX_OUTPUT_BYTES`].
pub(crate) const TRUNCATION_NOTICE: &str = "\n... [output truncated]";

/// Asynchronous executable tool exposed to the model.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Returns the wire-neutral specification advertised to the model.
    fn spec(&self) -> ToolSpec;

    /// Executes the tool with the given context and JSON arguments.
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError>;
}

/// Registry mapping tool names to their implementations.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// Creates an empty tool registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a tool registry pre-populated with [`default_tools`].
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        for tool in default_tools() {
            registry.register(tool);
        }
        registry
    }

    /// Registers a tool under its [`ToolSpec::name`], replacing any prior entry with the same name.
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.tools.insert(name, tool);
    }

    /// Looks up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Returns the [`ToolSpec`] for every registered tool in deterministic name order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    /// Dispatches a tool call by name.
    pub async fn execute(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::NotFound(name.to_owned()))?;
        tool.execute(ctx, args).await
    }
}

/// Returns the 4 built-in core tools: `read`, `write`, `edit`, and `bash`.
pub fn default_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(BashTool),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn default_registry_lists_all_builtin_tools() {
        let registry = ToolRegistry::with_defaults();
        let names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["bash", "edit", "read", "write"]);
        assert!(registry.get("read").is_some());
        assert!(registry.get("missing").is_none());
    }

    #[tokio::test]
    async fn registry_dispatch_and_not_found() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let registry = ToolRegistry::with_defaults();

        let write_out = registry
            .execute(
                &ctx,
                "write",
                json!({ "path": "hello.txt", "content": "hi\n" }),
            )
            .await
            .unwrap();
        assert!(!write_out.is_error);

        let read_out = registry
            .execute(&ctx, "read", json!({ "path": "hello.txt" }))
            .await
            .unwrap();
        assert_eq!(read_out.content, "     1\thi");

        let err = registry
            .execute(&ctx, "unknown", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(name) if name == "unknown"));
    }
}
