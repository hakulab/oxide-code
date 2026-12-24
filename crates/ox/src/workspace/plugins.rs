//! Plugin lifecycle, tool registry construction, and attachment resolver wiring.

mod discovery;
mod lifecycle;
mod prompts;
mod registry;
#[cfg(test)]
mod tests;

pub(super) use self::discovery::find_plugin_config;
pub(crate) use self::discovery::{
    PluginDiscoveryContext, fold_configured_plugins, inject_tools_sandbox_config,
    is_daemon_global_plugin, merge_inline_plugin_tables, resolve_effective_plugins,
    resolve_effective_plugins_with_ctx, resolve_official_plugin_binary,
};
pub(super) use self::lifecycle::spawn_plugins_best_effort;
pub(crate) use self::lifecycle::{
    PluginSpawnInputs, shutdown_plugins, spawn_plugins_and_hooks, spawn_single_plugin,
};
pub(crate) use self::prompts::{
    collect_plugin_prompt_sections, collect_plugin_prompt_sections_by_plugin,
    flatten_plugin_prompt_sections,
};
pub(super) use self::registry::attach_optional_plugins;
pub(crate) use self::registry::{
    SessionToolOverlay, SubagentWiring, build_attachment_resolver, build_tool_registry,
    build_tool_registry_with_overlay,
};
