//! Plugin discovery, lifecycle, prompt sections, and tool registry wiring.

mod discovery;
mod lifecycle;
mod prompts;
mod registry;

pub(crate) use self::discovery::{
    PluginDiscoveryContext, ProcessPluginDiscoveryEnv, SkillsConfigInjection,
    collect_referenced_auth_plugins, fold_configured_plugins, inject_skills_config,
    is_daemon_global_plugin, merge_inline_plugin_tables, official_plugin_project_config_files,
    resolve_effective_plugins, resolve_effective_plugins_with_ctx, resolve_official_plugin_binary,
};
pub(super) use self::discovery::{find_plugin_config, inject_tools_sandbox_config};
pub(crate) use self::lifecycle::{
    PluginSpawnInputs, shutdown_plugins, spawn_plugins_and_hooks, spawn_single_plugin,
};
pub(super) use self::lifecycle::{spawn_plugins, spawn_plugins_best_effort};
pub(super) use self::prompts::collect_plugin_prompt_sections;
pub(crate) use self::prompts::{
    collect_plugin_prompt_sections_by_plugin, flatten_plugin_prompt_sections,
    update_plugin_prompt_section_cache,
};
pub(crate) use self::registry::{
    SessionToolOverlay, SubagentWiring, build_attachment_resolver, build_tool_registry_with_overlay,
};
pub(super) use self::registry::{attach_optional_plugins, build_tool_registry};

#[cfg(test)]
mod tests;
