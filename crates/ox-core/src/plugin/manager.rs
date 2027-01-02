//! Plugin tool adapter, registry manager, and executable discovery helpers.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

#[cfg(doc)]
use super::PluginManifest;
use super::{
    PluginClient, PluginError, PromptSectionsParams, TaskCancelResult, ToolCallOptions,
    ToolDefinition,
};
use crate::message::ToolSpec;
use crate::prompt::PromptSection;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

/// [`Tool`] adapter backed by a remote tool hosted in a [`PluginClient`].
pub struct PluginTool {
    client: Arc<PluginClient>,
    fallback_spec: ToolDefinition,
}

impl PluginTool {
    /// Creates a new [`PluginTool`] delegating `spec` to `client`.
    pub fn new(client: Arc<PluginClient>, spec: ToolDefinition) -> Self {
        Self {
            client,
            fallback_spec: spec,
        }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn spec(&self) -> ToolSpec {
        self.client
            .tool_definition(&self.fallback_spec.name)
            .unwrap_or_else(|| {
                let mut removed = self.fallback_spec.clone();
                removed.read_only = false;
                removed.parallel_safe = false;
                removed
            })
    }

    fn is_available(&self) -> bool {
        self.client.has_tool(&self.fallback_spec.name)
    }

    fn supports_background(&self) -> bool {
        self.client.negotiated_protocol().capabilities.task_detach
            && self
                .client
                .tool_definition(&self.fallback_spec.name)
                .is_some_and(|spec| spec.backgroundable)
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        if !self.client.has_tool(&self.fallback_spec.name) {
            return Err(ToolError::NotFound(self.fallback_spec.name.clone()));
        }

        let options = ToolCallOptions {
            cwd: Some(ctx.cwd.as_path()),
            trusted: ctx.trusted,
            cancel: Some(&ctx.cancel),
            detach: self.supports_background().then_some(&ctx.detach),
            session_id: ctx.session_id.as_deref(),
            agent_id: ctx.agent_id.as_deref(),
        };

        match self
            .client
            .call_tool(&self.fallback_spec.name, args, options)
            .await
        {
            Ok(output) => Ok(output),
            Err(PluginError::Cancelled) => Ok(ToolOutput::error(crate::CANCELLED_BY_USER_MESSAGE)),
            Err(PluginError::Timeout(ms)) => Err(ToolError::Timeout(ms.div_ceil(1000))),
            Err(PluginError::Io(io_err)) => Err(ToolError::Io(io_err)),
            Err(other) => Err(ToolError::PreconditionFailed(other.to_string())),
        }
    }
}

/// Registry of active [`PluginClient`] instances for capability lookup and dispatch.
#[derive(Default, Clone)]
pub struct PluginManager {
    plugins: Vec<Arc<PluginClient>>,
}

impl fmt::Debug for PluginManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<String> = self
            .plugins
            .iter()
            .map(|p| p.manifest().name.clone())
            .collect();
        f.debug_struct("PluginManager")
            .field("plugins", &names)
            .finish()
    }
}

impl PluginManager {
    /// Creates an empty [`PluginManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`PluginManager`] populated with `plugins`.
    #[must_use]
    pub fn from_clients(plugins: Vec<Arc<PluginClient>>) -> Self {
        Self { plugins }
    }

    /// Registers an active [`PluginClient`].
    pub fn register(&mut self, client: Arc<PluginClient>) {
        self.plugins.push(client);
    }

    /// Returns all registered plugins in registration order.
    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.plugins
    }

    /// Looks up a registered plugin by its manifest [`PluginManifest::name`].
    pub fn get(&self, name: &str) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().name == name)
    }

    /// Returns the number of registered plugins currently marked unavailable.
    #[must_use]
    pub fn unavailable_count(&self) -> usize {
        self.plugins.iter().filter(|p| p.is_unavailable()).count()
    }

    /// Returns the manifest names of registered plugins currently marked unavailable, in
    /// registration order.
    #[must_use]
    pub fn unavailable_plugins(&self) -> Vec<String> {
        self.plugins
            .iter()
            .filter(|p| p.is_unavailable())
            .map(|p| p.manifest().name.clone())
            .collect()
    }

    /// Returns the first registered plugin advertising `compaction = true` in its manifest.
    pub fn find_compactor(&self) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().compaction)
    }

    /// Collects dynamic and static prompt sections and preloaded context tags across all
    /// registered plugins in registration order.
    pub async fn collect_prompt_sections(
        &self,
        params: &PromptSectionsParams,
    ) -> (Vec<PromptSection>, Vec<String>) {
        let mut sections = Vec::new();
        let mut context_tags = Vec::new();

        for client in &self.plugins {
            if client
                .negotiated_protocol()
                .capabilities
                .dynamic_prompt_sections
            {
                match client.prompt_sections(params).await {
                    Ok(result) => {
                        sections.extend(result.sections);
                        context_tags.extend(result.context_tags);
                    }
                    Err(err) => {
                        let plugin = client.name();
                        tracing::warn!(
                            plugin = %plugin,
                            error = %err,
                            "failed to collect dynamic plugin prompt sections, falling back to static manifest sections"
                        );
                        sections.extend(client.manifest().prompt_sections.clone());
                    }
                }
            } else {
                sections.extend(client.manifest().prompt_sections.clone());
            }
        }

        (sections, context_tags)
    }

    /// Requests cancellation of `task_id` on the registered plugin named `plugin_name`.
    ///
    /// Returns `Ok(TaskCancelResult { cancelled: false })` if no plugin with `plugin_name` is
    /// registered.
    pub async fn cancel_task(
        &self,
        plugin_name: &str,
        task_id: &str,
    ) -> Result<TaskCancelResult, PluginError> {
        let Some(client) = self.get(plugin_name) else {
            return Ok(TaskCancelResult { cancelled: false });
        };
        client.cancel_task(task_id).await
    }

    /// Finds the best converter plugin for `media_type`.
    ///
    /// Explicit `overrides` (mapping a media type or wildcard pattern to a plugin name) take
    /// precedence over manifest declarations with strict specificity `exact > type/* > */* or *`.
    /// Otherwise, returns the first registered plugin whose
    /// [`PluginManifest::attachment_converters`] matches `media_type`.
    pub fn find_attachment_converter(
        &self,
        media_type: &str,
        overrides: &BTreeMap<String, String>,
    ) -> Option<&Arc<PluginClient>> {
        let mut type_wildcard_match: Option<&str> = None;
        let mut catchall_match: Option<&str> = None;
        for (pattern, plugin_name) in overrides {
            if !crate::attachments::media_type_matches(pattern, media_type) {
                continue;
            }
            let trimmed = crate::attachments::strip_mime_params(pattern);
            if !trimmed.contains('*') {
                return self.get(plugin_name);
            }
            if trimmed == "*" || trimmed == "*/*" {
                if catchall_match.is_none() {
                    catchall_match = Some(plugin_name.as_str());
                }
            } else if type_wildcard_match.is_none() {
                type_wildcard_match = Some(plugin_name.as_str());
            }
        }
        if let Some(plugin_name) = type_wildcard_match.or(catchall_match) {
            return self.get(plugin_name);
        }

        self.plugins.iter().find(|client| {
            client
                .manifest()
                .attachment_converters
                .iter()
                .any(|pattern| crate::attachments::media_type_matches(pattern, media_type))
        })
    }
}

/// Registers every tool declared in `client.manifest().tools` into `registry`.
pub fn register_plugin_tools(registry: &mut ToolRegistry, client: &Arc<PluginClient>) {
    for spec in &client.manifest().tools {
        registry.register(Arc::new(PluginTool::new(Arc::clone(client), spec.clone())));
    }
}

/// Resolves a plugin executable by `name`, checking the directory containing the current
/// executable first and then absolute entries on `PATH`.
#[must_use]
pub fn resolve_plugin_binary(name: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_plugin_binary_in(name, exe_dir.as_deref(), path_env.as_deref())
}

/// Resolves a plugin executable by `name` in `exe_dir` (if provided) and then absolute entries in
/// `path_env`.
#[must_use]
pub fn resolve_plugin_binary_in(
    name: &str,
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = exe_dir {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

/// Returns `true` when `path` is a regular file with any Unix execute permission bit set.
#[must_use]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}
