//! Core built-in tools, execution context, file drift tracking, and tool registry.

pub mod bash;
pub mod display;
pub mod edit;
pub mod file_tracker;
pub mod read;
pub mod write;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub use self::bash::BashTool;
pub use self::display::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS,
    ToolDisplay, extract_display_summary, lang_from_path, sanitize_single_line,
    truncate_display_text,
};
pub use self::edit::EditTool;
pub use self::file_tracker::{FileStamp, FileTracker};
pub use self::read::ReadTool;
pub use self::write::WriteTool;
use crate::message::ToolSpec;

/// Built-in meta-tool name used by the model to load schemas for deferred tools.
pub const LOAD_TOOL_SCHEMAS_NAME: &str = "load_tool_schemas";

/// Maximum tool output size in bytes before truncation.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Suffix appended when tool output exceeds [`MAX_OUTPUT_BYTES`].
pub(crate) const TRUNCATION_NOTICE: &str = "\n... [output truncated]";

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
    /// Optional structured presentation payload for UI hosts.
    pub display: Option<ToolDisplay>,
}

impl ToolOutput {
    /// Creates a successful tool output.
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            display: None,
        }
    }

    /// Creates an error tool output.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            display: None,
        }
    }

    /// Attaches a structured [`ToolDisplay`] payload to this tool output.
    #[must_use]
    pub fn with_display(mut self, display: ToolDisplay) -> Self {
        self.display = Some(display);
        self
    }
}

/// Shared execution context passed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory used to resolve relative paths and run commands.
    pub cwd: PathBuf,
    /// Shared tracker enforcing read-before-edit and external drift detection.
    pub file_tracker: Arc<FileTracker>,
    /// Cancellation token observed by long-running tools such as `bash`.
    pub cancel: CancellationToken,
}

impl ToolContext {
    /// Creates a new tool context rooted at `cwd` with a fresh [`FileTracker`].
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            file_tracker: Arc::new(FileTracker::new()),
            cancel: CancellationToken::new(),
        }
    }

    /// Returns a copy of this context bound to `cancel`.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Resolves `path` against `self.cwd` when relative, or returns it as-is when absolute.
    pub fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }
}

/// Asynchronous executable tool exposed to the model.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Returns the wire-neutral specification advertised to the model.
    fn spec(&self) -> ToolSpec;

    /// Executes the tool with the given context and JSON arguments.
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError>;
}

/// Registry mapping tool names to their implementations.
#[derive(Clone, Default)]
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

    /// Returns `true` if any registered tool has [`ToolSpec::deferred`] set.
    pub fn has_deferred(&self) -> bool {
        self.tools.values().any(|tool| tool.spec().deferred)
    }

    /// Returns [`ToolSpec`] entries for all eager tools plus any deferred tools whose names appear
    /// in `active_deferred`, in deterministic name order.
    pub fn active_specs(&self, active_deferred: &BTreeSet<&str>) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|tool| tool.spec())
            .filter(|spec| !spec.deferred || active_deferred.contains(spec.name.as_str()))
            .collect()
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

/// Returns the [`ToolSpec`] for the built-in [`LOAD_TOOL_SCHEMAS_NAME`] meta-tool.
pub fn load_tool_schemas_spec() -> ToolSpec {
    ToolSpec {
        name: LOAD_TOOL_SCHEMAS_NAME.to_owned(),
        description: "Load full JSON input schemas for deferred tools (such as MCP tools) so they can be called in subsequent turns.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Qualified names of deferred tools whose full schemas should be loaded."
                }
            },
            "required": ["names"]
        }),
        deferred: false,
        display_arg: Some("names".to_owned()),
    }
}

/// Executes [`LOAD_TOOL_SCHEMAS_NAME`], returning the tool output and the list of valid deferred
/// tool names that should be activated for subsequent turns.
pub fn execute_load_tool_schemas(args: &Value, tools: &ToolRegistry) -> (ToolOutput, Vec<String>) {
    let Some(raw_names) = args.get("names").and_then(Value::as_array) else {
        return (
            ToolOutput::error("invalid arguments: `names` must be an array of tool names"),
            Vec::new(),
        );
    };

    let mut requested: Vec<&str> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for item in raw_names {
        let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return (
                ToolOutput::error(
                    "invalid arguments: every entry in `names` must be a non-empty string",
                ),
                Vec::new(),
            );
        };
        if seen.insert(name) {
            requested.push(name);
        }
    }

    if requested.is_empty() {
        return (
            ToolOutput::error("invalid arguments: `names` must contain at least one tool name"),
            Vec::new(),
        );
    }

    let mut loaded = Vec::new();
    let mut activated = Vec::new();
    let mut missing: Vec<&str> = Vec::new();

    for name in requested {
        if let Some(tool) = tools.get(name) {
            let spec = tool.spec();
            if spec.deferred {
                activated.push(spec.name.clone());
            }
            loaded.push(spec.name);
        } else {
            missing.push(name);
        }
    }

    if loaded.is_empty() {
        return (
            ToolOutput::error(format!("No matching tools found: {}", missing.join(", "))),
            Vec::new(),
        );
    }

    let loaded_summary = loaded.join(", ");
    let mut message = format!(
        "Loaded tool schemas for: {loaded_summary}. They are now available to call in subsequent turns."
    );
    let mut fields = vec![DisplayField {
        key: "loaded".to_owned(),
        value: loaded_summary.clone(),
    }];
    if !missing.is_empty() {
        let unknown = missing.join(", ");
        _ = write!(message, "\nUnknown tools: {unknown}");
        fields.push(DisplayField {
            key: "unknown".to_owned(),
            value: unknown,
        });
    }

    let display = ToolDisplay::default()
        .with_summary(loaded_summary)
        .with_preview(format!("{} loaded", loaded.len()))
        .with_block(DisplayBlock::Fields {
            title: None,
            fields,
        });

    (ToolOutput::ok(message).with_display(display), activated)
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
        assert_eq!(read_out.content, "1\thi");

        let err = registry
            .execute(&ctx, "unknown", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(name) if name == "unknown"));
    }

    #[test]
    fn registry_has_deferred_and_active_specs_filter_correctly() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubDeferredTool {
            name: "eager",
            deferred: false,
        }));
        assert!(!registry.has_deferred());

        registry.register(Arc::new(StubDeferredTool {
            name: "mcp__alpha",
            deferred: true,
        }));
        registry.register(Arc::new(StubDeferredTool {
            name: "mcp__beta",
            deferred: true,
        }));
        assert!(registry.has_deferred());

        let active_none: Vec<String> = registry
            .active_specs(&BTreeSet::new())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(active_none, vec!["eager"]);

        let active_alpha = BTreeSet::from(["mcp__alpha"]);
        let active_some: Vec<String> = registry
            .active_specs(&active_alpha)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(active_some, vec!["eager", "mcp__alpha"]);
    }

    #[test]
    fn execute_load_tool_schemas_handles_valid_partial_and_error_inputs() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubDeferredTool {
            name: "eager",
            deferred: false,
        }));
        registry.register(Arc::new(StubDeferredTool {
            name: "mcp__alpha",
            deferred: true,
        }));

        let (out, activated) = execute_load_tool_schemas(&json!({}), &registry);
        assert!(out.is_error);
        assert_eq!(activated, Vec::<String>::new());

        let (out, activated) = execute_load_tool_schemas(&json!({ "names": [] }), &registry);
        assert!(out.is_error);
        assert_eq!(activated, Vec::<String>::new());

        let (out, activated) = execute_load_tool_schemas(&json!({ "names": ["  "] }), &registry);
        assert!(out.is_error);
        assert_eq!(activated, Vec::<String>::new());

        let (out, activated) =
            execute_load_tool_schemas(&json!({ "names": ["missing"] }), &registry);
        assert!(out.is_error);
        assert!(out.content.contains("missing"));
        assert_eq!(activated, Vec::<String>::new());

        let (out, activated) = execute_load_tool_schemas(
            &json!({ "names": ["mcp__alpha", "mcp__alpha", "eager", "missing"] }),
            &registry,
        );
        assert!(!out.is_error);
        assert_eq!(activated, vec!["mcp__alpha"]);
        assert!(out.content.contains("mcp__alpha"));
        assert!(out.content.contains("Unknown tools: missing"));
        let display = out.display.expect("load_tool_schemas should set display");
        assert_eq!(display.summary.as_deref(), Some("mcp__alpha, eager"));
        assert_eq!(display.preview.as_deref(), Some("2 loaded"));
        assert_eq!(
            display.blocks,
            vec![DisplayBlock::Fields {
                title: None,
                fields: vec![
                    DisplayField {
                        key: "loaded".into(),
                        value: "mcp__alpha, eager".into(),
                    },
                    DisplayField {
                        key: "unknown".into(),
                        value: "missing".into(),
                    },
                ],
            }]
        );
        assert_eq!(
            load_tool_schemas_spec().display_arg.as_deref(),
            Some("names")
        );
    }

    struct StubDeferredTool {
        name: &'static str,
        deferred: bool,
    }

    #[async_trait]
    impl Tool for StubDeferredTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.to_owned(),
                description: "stub".to_owned(),
                input_schema: json!({ "type": "object" }),
                deferred: self.deferred,
                display_arg: None,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::ok("ok"))
        }
    }
}
