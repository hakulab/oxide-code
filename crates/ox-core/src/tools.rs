//! Core tool trait, execution context, and tool registry.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use indoc::indoc;
use ox_protocol::display::{DisplayBlock, DisplayField, ToolDisplay, sanitize_single_line};
use ox_protocol::plugin::FileChangeSnapshot;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::message::ToolSpec;

/// Built-in meta-tool name used by the model to load schemas for deferred tools.
pub const LOAD_TOOL_SCHEMAS_NAME: &str = "load_tool_schemas";

/// Built-in meta-tool name exposed in [`SessionMode::Plan`](crate::permissions::SessionMode::Plan)
/// so the model can request user confirmation to leave Plan mode.
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "exit_plan_mode";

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
    /// Optional opaque structured presentation payload for UI hosts.
    pub display: Option<Value>,
    /// Pre-edit file snapshots recorded by mutating tools during this invocation.
    pub file_changes: Vec<FileChangeSnapshot>,
}

impl ToolOutput {
    /// Creates a successful tool output.
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            display: None,
            file_changes: Vec::new(),
        }
    }

    /// Creates an error tool output.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
        }
    }

    /// Attaches an opaque structured presentation payload to this tool output.
    #[must_use]
    pub fn with_display(mut self, display: Value) -> Self {
        self.display = Some(display);
        self
    }

    /// Attaches pre-edit file snapshots to this tool output.
    #[must_use]
    pub fn with_file_changes(mut self, file_changes: Vec<FileChangeSnapshot>) -> Self {
        self.file_changes = file_changes;
        self
    }
}

/// Callback sink used by long-running tools to emit concise single-line progress updates.
#[derive(Clone)]
pub struct ToolProgressSink(Arc<dyn Fn(&str) + Send + Sync>);

impl ToolProgressSink {
    /// Creates a new progress sink backed by `f`.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        Self(Arc::new(f))
    }

    /// Reports a progress detail string to the backing callback.
    pub fn report(&self, detail: &str) {
        (self.0)(detail);
    }
}

impl fmt::Debug for ToolProgressSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ToolProgressSink(..)")
    }
}

/// Shared execution context passed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory used to resolve relative paths and run commands.
    pub cwd: PathBuf,
    /// Whether the host trusts `cwd` to load project-local state or configuration.
    pub trusted: Option<bool>,
    /// Cancellation token observed by long-running tools.
    pub cancel: CancellationToken,
    /// Detach token signaled when the user promotes a foreground tool call to the background.
    pub detach: CancellationToken,
    /// Active session identifier for the calling agent, if any.
    pub session_id: Option<String>,
    /// Identifier of the calling agent (for example `"root"`, `"subagent-1"`, or
    /// `"teammate:reviewer"`), if any.
    pub agent_id: Option<String>,
    /// Optional live progress sink for reporting concise status updates during execution.
    pub progress: Option<ToolProgressSink>,
}

impl ToolContext {
    /// Creates a new tool context rooted at `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            trusted: None,
            cancel: CancellationToken::new(),
            detach: CancellationToken::new(),
            session_id: None,
            agent_id: None,
            progress: None,
        }
    }

    /// Returns a copy of this context with workspace trust set to `trusted`.
    #[must_use]
    pub const fn with_trusted(mut self, trusted: bool) -> Self {
        self.trusted = Some(trusted);
        self
    }

    /// Returns a copy of this context bound to `cancel`.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Returns a copy of this context bound to `detach`.
    #[must_use]
    pub fn with_detach(mut self, detach: CancellationToken) -> Self {
        self.detach = detach;
        self
    }

    /// Returns a copy of this context bound to `session_id`.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Returns a copy of this context bound to `agent_id`.
    #[must_use]
    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    /// Returns a copy of this context bound to `progress`.
    #[must_use]
    pub fn with_progress(mut self, progress: ToolProgressSink) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Reports a live progress update when a [`ToolProgressSink`] is attached.
    pub fn report_progress(&self, detail: &str) {
        if let Some(progress) = &self.progress {
            progress.report(detail);
        }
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

    /// Returns `true` when this tool is still available for advertisement and execution.
    ///
    /// Dynamic adapters override this to return `false` when a backing plugin removes the tool
    /// after restart.
    fn is_available(&self) -> bool {
        true
    }

    /// Returns `true` when this tool can promote an active foreground execution to the background
    /// upon [`ToolContext::detach`] cancellation.
    fn supports_background(&self) -> bool {
        false
    }

    /// Executes the tool with the given context and JSON arguments.
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError>;
}

/// Registry mapping tool names to their implementations.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    read_only_only: bool,
    read_only_exempt: BTreeSet<String>,
    include_subagent_only: bool,
}

impl ToolRegistry {
    /// Creates an empty tool registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty tool registry restricted to tools whose live [`ToolSpec::read_only`] is
    /// `true`.
    #[must_use]
    pub fn new_read_only() -> Self {
        Self {
            tools: BTreeMap::new(),
            read_only_only: true,
            read_only_exempt: BTreeSet::new(),
            include_subagent_only: false,
        }
    }

    /// Controls whether tools marked [`ToolSpec::subagent_only`] are visible in this registry.
    #[must_use]
    pub const fn with_subagent_only(mut self, include: bool) -> Self {
        self.include_subagent_only = include;
        self
    }

    /// Updates whether tools marked [`ToolSpec::subagent_only`] are visible in this registry.
    pub const fn set_include_subagent_only(&mut self, include: bool) {
        self.include_subagent_only = include;
    }

    /// Registers a tool under its [`ToolSpec::name`], replacing any prior entry with the same name.
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.read_only_exempt.remove(&name);
        self.tools.insert(name, tool);
    }

    /// Registers a tool that remains visible even when this registry enforces `read_only_only`
    /// filtering (for example teammate mailbox tools).
    pub(crate) fn register_read_only_exempt(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.read_only_exempt.insert(name.clone());
        self.tools.insert(name, tool);
    }

    /// Looks up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .get(name)
            .filter(|tool| self.is_visible(tool.as_ref()))
            .cloned()
    }

    /// Looks up a visible registered tool together with its resolved [`ToolSpec`] in one call.
    pub(crate) fn get_with_spec(&self, name: &str) -> Option<(Arc<dyn Tool>, ToolSpec)> {
        let tool = self.tools.get(name)?;
        if !tool.is_available() {
            return None;
        }
        let spec = tool.spec();
        self.allows_in_mode(&spec, false)
            .then(|| (Arc::clone(tool), spec))
    }

    /// Removes a registered tool by name, returning it if present.
    pub fn remove(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.read_only_exempt.remove(name);
        self.tools.remove(name)
    }

    /// Returns a single-line summary for `name` and `arguments`, including built-in meta-tools.
    pub fn display_summary(&self, name: &str, arguments: &Value) -> Option<String> {
        let display_arg = if name == LOAD_TOOL_SCHEMAS_NAME {
            load_tool_schemas_spec().display_arg
        } else if name == EXIT_PLAN_MODE_TOOL_NAME {
            exit_plan_mode_spec().display_arg
        } else {
            self.get(name).and_then(|tool| tool.spec().display_arg)
        };
        ox_protocol::display::extract_display_summary(display_arg.as_deref(), arguments)
    }

    /// Returns whether `name` is a read-only tool, including built-in meta-tools, or `None` if
    /// unknown.
    #[must_use]
    pub fn is_read_only(&self, name: &str) -> Option<bool> {
        if matches!(name, LOAD_TOOL_SCHEMAS_NAME | EXIT_PLAN_MODE_TOOL_NAME) {
            Some(true)
        } else {
            self.get(name).map(|tool| tool.spec().read_only)
        }
    }

    /// Returns the [`ToolSpec`] for every registered tool in deterministic name order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.is_available())
            .map(|tool| tool.spec())
            .filter(|spec| self.allows_in_mode(spec, false))
            .collect()
    }

    /// Returns `true` if any registered tool matching `read_only` filtering has
    /// [`ToolSpec::deferred`] set.
    pub fn has_deferred_for_mode(&self, read_only: bool) -> bool {
        self.tools.values().any(|tool| {
            if !tool.is_available() {
                return false;
            }
            let spec = tool.spec();
            spec.deferred && self.allows_in_mode(&spec, read_only)
        })
    }

    /// Returns [`ToolSpec`] entries for all available deferred tools matching `read_only`
    /// filtering in deterministic name order.
    pub fn deferred_specs_for_mode(&self, read_only: bool) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.is_available())
            .map(|tool| tool.spec())
            .filter(|spec| spec.deferred && self.allows_in_mode(spec, read_only))
            .collect()
    }

    /// Returns [`ToolSpec`] entries for all eager tools plus any deferred tools whose names appear
    /// in `active_deferred`, restricting to `read_only` tools when `read_only` is `true`.
    pub fn active_specs_for_mode(
        &self,
        active_deferred: &BTreeSet<&str>,
        read_only: bool,
    ) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.is_available())
            .map(|tool| tool.spec())
            .filter(|spec| {
                self.allows_in_mode(spec, read_only)
                    && (!spec.deferred || active_deferred.contains(spec.name.as_str()))
            })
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

    /// Iterates all available tools eligible for subagent inheritance, bypassing the
    /// `include_subagent_only` gate while still enforcing `read_only_only`.
    pub(crate) fn iter_available_for_subagent(
        &self,
    ) -> impl Iterator<Item = (Arc<dyn Tool>, ToolSpec)> + '_ {
        self.tools.values().filter_map(|tool| {
            if !tool.is_available() {
                return None;
            }
            let spec = tool.spec();
            let allowed = !self.read_only_only
                || spec.read_only
                || self.read_only_exempt.contains(&spec.name);
            allowed.then(|| (Arc::clone(tool), spec))
        })
    }

    fn is_visible(&self, tool: &dyn Tool) -> bool {
        tool.is_available() && self.allows_in_mode(&tool.spec(), false)
    }

    fn allows_in_mode(&self, spec: &ToolSpec, read_only: bool) -> bool {
        (!spec.subagent_only || self.include_subagent_only)
            && (!read_only || spec.read_only)
            && (!self.read_only_only
                || spec.read_only
                || self.read_only_exempt.contains(&spec.name))
    }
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
        read_only: true,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("names".to_owned()),
    }
}

/// Formats a markdown system-prompt section advertising deferred `specs` loadable via
/// [`LOAD_TOOL_SCHEMAS_NAME`], or `None` when `specs` is empty.
#[must_use]
pub fn format_deferred_tools_section(specs: &[ToolSpec]) -> Option<String> {
    if specs.is_empty() {
        return None;
    }

    let mut grouped: BTreeMap<&str, Vec<&ToolSpec>> = BTreeMap::new();
    let mut ungrouped: Vec<&ToolSpec> = Vec::new();
    for spec in specs {
        if let Some((prefix, tool)) = spec.name.split_once("__")
            && !prefix.is_empty()
            && !tool.is_empty()
        {
            grouped.entry(prefix).or_default().push(spec);
        } else {
            ungrouped.push(spec);
        }
    }

    let mut content = String::from(indoc! {"
        ## Deferred Tools

        The following tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them."
    });

    if grouped.is_empty() {
        content.push('\n');
        append_deferred_tool_entries(&mut content, &ungrouped);
        return Some(content);
    }

    for (prefix, group_specs) in grouped {
        _ = write!(content, "\n\n### {prefix}");
        append_deferred_tool_entries(&mut content, &group_specs);
    }

    if !ungrouped.is_empty() {
        content.push_str("\n\n### other");
        append_deferred_tool_entries(&mut content, &ungrouped);
    }

    Some(content)
}

fn append_deferred_tool_entries(content: &mut String, specs: &[&ToolSpec]) {
    for spec in specs {
        let name = &spec.name;
        match sanitize_single_line(&spec.description) {
            Some(desc) => _ = write!(content, "\n- `{name}`: {desc}"),
            None => _ = write!(content, "\n- `{name}`"),
        }
    }
}

#[derive(Deserialize)]
struct LoadToolSchemasArgs {
    names: Vec<String>,
}

/// Returns the [`ToolSpec`] for the built-in [`EXIT_PLAN_MODE_TOOL_NAME`] meta-tool.
pub fn exit_plan_mode_spec() -> ToolSpec {
    ToolSpec {
        name: EXIT_PLAN_MODE_TOOL_NAME.to_owned(),
        description: "Request user confirmation to exit Plan mode and re-enable mutating tools. Only call this after presenting a concrete plan ready for execution.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "Optional concise summary of the proposed plan shown in the confirmation prompt."
                }
            }
        }),
        deferred: false,
        read_only: true,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("summary".to_owned()),
    }
}

/// Executes [`LOAD_TOOL_SCHEMAS_NAME`], optionally limiting schemas to `read_only` tools.
pub fn execute_load_tool_schemas_filtered(
    args: &Value,
    tools: &ToolRegistry,
    read_only: bool,
) -> (ToolOutput, Vec<String>) {
    let Ok(parsed) = serde_json::from_value::<LoadToolSchemasArgs>(args.clone()) else {
        return (
            ToolOutput::error("invalid arguments: `names` must be an array of tool names"),
            Vec::new(),
        );
    };

    let mut requested: Vec<&str> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for item in &parsed.names {
        let name = item.trim();
        if name.is_empty() {
            return (
                ToolOutput::error(
                    "invalid arguments: every entry in `names` must be a non-empty string",
                ),
                Vec::new(),
            );
        }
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
            if read_only && !spec.read_only {
                missing.push(name);
                continue;
            }
            if spec.deferred {
                activated.push(spec.name.clone());
            }
            loaded.push(spec.name);
        } else {
            missing.push(name);
        }
    }

    if loaded.is_empty() {
        let missing = missing.join(", ");
        return (
            ToolOutput::error(format!("No matching tools found: {missing}")),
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

    let loaded_count = loaded.len();
    let display = ToolDisplay::default()
        .with_summary(loaded_summary)
        .with_preview(format!("{loaded_count} loaded"))
        .with_block(DisplayBlock::Fields {
            title: None,
            fields,
        });
    let display_value =
        serde_json::to_value(display).expect("ToolDisplay serialization is infallible");

    (
        ToolOutput::ok(message).with_display(display_value),
        activated,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::test_support::StubTool;

    #[test]
    fn tool_context_progress_sink_reports_and_clones() {
        let empty_ctx = ToolContext::new("/workspace");
        empty_ctx.report_progress("ignored without sink");

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_ref = Arc::clone(&recorded);
        let sink = ToolProgressSink::new(move |detail| {
            recorded_ref
                .lock()
                .expect("lock recorded")
                .push(detail.to_owned());
        });
        let ctx = empty_ctx.with_progress(sink);
        let cloned_ctx = ctx.clone();

        ctx.report_progress("turn 1 · thinking");
        cloned_ctx.report_progress("turn 1 · grep");

        assert_eq!(
            *recorded.lock().expect("lock recorded"),
            vec!["turn 1 · thinking".to_owned(), "turn 1 · grep".to_owned()]
        );
    }

    #[test]
    fn registry_lists_registered_tools_in_deterministic_order() {
        let mut registry = ToolRegistry::new();
        assert_eq!(registry.specs(), Vec::<ToolSpec>::new());

        registry.register(Arc::new(StubTool::new("zeta")));
        registry.register(Arc::new(StubTool::new("alpha")));

        let names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
        assert!(registry.get("alpha").is_some());
        assert!(registry.get("missing").is_none());
        assert_eq!(registry.is_read_only(LOAD_TOOL_SCHEMAS_NAME), Some(true));
        assert_eq!(registry.is_read_only(EXIT_PLAN_MODE_TOOL_NAME), Some(true));
        assert_eq!(registry.is_read_only("missing"), None);
    }

    #[test]
    fn removing_or_reregistering_exempt_tool_enforces_read_only_only() {
        let mut registry = ToolRegistry::new_read_only();
        registry.register_read_only_exempt(Arc::new(StubTool::new("mailbox")));
        assert!(registry.get("mailbox").is_some());

        assert!(registry.remove("mailbox").is_some());
        registry.register(Arc::new(StubTool::new("mailbox")));
        assert!(
            registry.get("mailbox").is_none(),
            "re-registering a removed exempt tool as non-exempt must enforce read_only_only"
        );

        registry.register_read_only_exempt(Arc::new(StubTool::new("mailbox")));
        assert!(registry.get("mailbox").is_some());
        registry.register(Arc::new(StubTool::new("mailbox")));
        assert!(
            registry.get("mailbox").is_none(),
            "overwriting an exempt tool via register() must clear its exemption"
        );
    }

    #[tokio::test]
    async fn registry_dispatch_and_not_found() {
        let dir = tempdir().expect("create tempdir");
        let ctx = ToolContext::new(dir.path());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool::new("echo")));

        let out = registry
            .execute(&ctx, "echo", json!({}))
            .await
            .expect("registered tool succeeds");
        assert!(!out.is_error);
        assert_eq!(out.content, "ok");

        let err = registry
            .execute(&ctx, "unknown", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(name) if name == "unknown"));
    }

    #[test]
    fn registry_has_deferred_and_active_specs_filter_correctly() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool::new("eager")));
        assert!(!registry.has_deferred_for_mode(false));

        registry.register(Arc::new(StubTool::new("mcp__alpha").deferred()));
        registry.register(Arc::new(StubTool::new("mcp__beta").deferred()));
        assert!(registry.has_deferred_for_mode(false));

        let active_none: Vec<String> = registry
            .active_specs_for_mode(&BTreeSet::new(), false)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(active_none, vec!["eager"]);

        let active_alpha = BTreeSet::from(["mcp__alpha"]);
        let active_some: Vec<String> = registry
            .active_specs_for_mode(&active_alpha, false)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(active_some, vec!["eager", "mcp__alpha"]);
    }

    #[test]
    fn registry_hides_subagent_only_tools_until_enabled_and_exposes_them_for_subagents() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool::new("shared").read_only()));
        registry.register(Arc::new(
            StubTool::new("mcp__private_read")
                .read_only()
                .subagent_only(),
        ));
        registry.register(Arc::new(
            StubTool::new("mcp__private_write")
                .deferred()
                .subagent_only(),
        ));

        let root_specs: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(root_specs, vec!["shared"]);
        assert!(registry.get("mcp__private_read").is_none());
        assert!(registry.get("mcp__private_write").is_none());
        assert!(!registry.has_deferred_for_mode(false));

        let (out, activated) = execute_load_tool_schemas_filtered(
            &json!({ "names": ["mcp__private_write"] }),
            &registry,
            false,
        );
        assert!(out.is_error);
        assert_eq!(activated, Vec::<String>::new());

        let subagent_visible = crate::subagent::filter_tool_registry(&registry, None, false);
        let subagent_names: Vec<String> = subagent_visible
            .specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            subagent_names,
            vec!["mcp__private_read", "mcp__private_write", "shared"]
        );
        assert!(subagent_visible.get("mcp__private_write").is_some());
        assert!(subagent_visible.has_deferred_for_mode(false));

        let subagent_ro = crate::subagent::filter_tool_registry(&registry, None, true);
        let subagent_ro_names: Vec<String> =
            subagent_ro.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(subagent_ro_names, vec!["mcp__private_read", "shared"]);

        let subagent_allow = crate::subagent::filter_tool_registry(
            &registry,
            Some(&["mcp__private_write".to_owned()]),
            false,
        );
        let subagent_allow_names: Vec<String> =
            subagent_allow.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(subagent_allow_names, vec!["mcp__private_write"]);

        registry.set_include_subagent_only(true);
        assert_eq!(registry.specs().len(), 3);
        registry.set_include_subagent_only(false);
        assert_eq!(registry.specs().len(), 1);
    }

    #[test]
    fn execute_load_tool_schemas_handles_valid_partial_and_error_inputs() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool::new("eager")));
        registry.register(Arc::new(StubTool::new("mcp__alpha").deferred()));

        let (out, activated) = execute_load_tool_schemas_filtered(
            &json!({ "names": ["mcp__alpha", "mcp__alpha", "eager", "missing"] }),
            &registry,
            false,
        );
        assert!(!out.is_error);
        assert_eq!(activated, vec!["mcp__alpha"]);
        assert!(out.content.contains("mcp__alpha"));
        assert!(out.content.contains("Unknown tools: missing"));
        let display = out.display.expect("load_tool_schemas should set display");
        assert_eq!(
            display,
            json!({
                "summary": "mcp__alpha, eager",
                "preview": "2 loaded",
                "blocks": [{
                    "type": "fields",
                    "fields": [
                        { "key": "loaded", "value": "mcp__alpha, eager" },
                        { "key": "unknown", "value": "missing" },
                    ],
                }],
            })
        );
        assert_eq!(
            load_tool_schemas_spec().display_arg.as_deref(),
            Some("names")
        );

        let error_cases = [
            ("missing names field", json!({}), None),
            ("empty names list", json!({ "names": [] }), None),
            ("blank name entry", json!({ "names": ["  "] }), None),
            (
                "unknown tool",
                json!({ "names": ["missing"] }),
                Some("missing"),
            ),
        ];
        for (label, args, expected_substr) in error_cases {
            let (out, activated) = execute_load_tool_schemas_filtered(&args, &registry, false);
            assert!(out.is_error, "case `{label}` expected error output");
            assert_eq!(activated, Vec::<String>::new(), "case `{label}`");
            if let Some(substr) = expected_substr {
                assert!(
                    out.content.contains(substr),
                    "case `{label}` expected content containing `{substr}`, got `{}`",
                    out.content
                );
            }
        }
    }

    #[test]
    fn deferred_specs_for_mode_filters_by_mode_and_subagent_visibility() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool::new("eager_read").read_only()));
        registry.register(Arc::new(StubTool::new("mcp__zeta_write").deferred()));
        registry.register(Arc::new(
            StubTool::new("mcp__alpha_read").deferred().read_only(),
        ));
        registry.register(Arc::new(
            StubTool::new("mcp__private_read")
                .deferred()
                .read_only()
                .subagent_only(),
        ));

        let all_names: Vec<String> = registry
            .deferred_specs_for_mode(false)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(all_names, vec!["mcp__alpha_read", "mcp__zeta_write"]);

        let read_only_names: Vec<String> = registry
            .deferred_specs_for_mode(true)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(read_only_names, vec!["mcp__alpha_read"]);

        registry.set_include_subagent_only(true);
        let subagent_ro_names: Vec<String> = registry
            .deferred_specs_for_mode(true)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            subagent_ro_names,
            vec!["mcp__alpha_read", "mcp__private_read"]
        );
    }

    #[test]
    fn format_deferred_tools_section_handles_empty_grouped_ungrouped_mixed_and_multiline() {
        assert_eq!(format_deferred_tools_section(&[]), None);

        let grouped_specs = vec![
            StubTool::new("alpha__first")
                .deferred()
                .with_description("Line one\n  line two")
                .spec(),
            StubTool::new("alpha__second")
                .deferred()
                .with_description("   \n\t ")
                .spec(),
            StubTool::new("beta__run")
                .deferred()
                .with_description("Run beta")
                .spec(),
        ];
        assert_eq!(
            format_deferred_tools_section(&grouped_specs).as_deref(),
            Some(indoc! {"
                ## Deferred Tools

                The following tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them.

                ### alpha
                - `alpha__first`: Line one line two
                - `alpha__second`

                ### beta
                - `beta__run`: Run beta"
            })
        );

        let ungrouped_specs = vec![
            StubTool::new("custom_a")
                .deferred()
                .with_description("Custom A")
                .spec(),
            StubTool::new("__leading")
                .deferred()
                .with_description("")
                .spec(),
            StubTool::new("trailing__")
                .deferred()
                .with_description("Trailing")
                .spec(),
        ];
        assert_eq!(
            format_deferred_tools_section(&ungrouped_specs).as_deref(),
            Some(indoc! {"
                ## Deferred Tools

                The following tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them.

                - `custom_a`: Custom A
                - `__leading`
                - `trailing__`: Trailing"
            })
        );

        let mixed_specs = vec![
            StubTool::new("docs__search")
                .deferred()
                .with_description("Search docs")
                .spec(),
            StubTool::new("standalone")
                .deferred()
                .with_description("Standalone helper")
                .spec(),
        ];
        assert_eq!(
            format_deferred_tools_section(&mixed_specs).as_deref(),
            Some(indoc! {"
                ## Deferred Tools

                The following tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them.

                ### docs
                - `docs__search`: Search docs

                ### other
                - `standalone`: Standalone helper"
            })
        );
    }
}
