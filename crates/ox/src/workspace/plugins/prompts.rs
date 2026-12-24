//! Plugin prompt section collection and flattening.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ox_core::plugin::{PluginClient, PromptSectionsParams};
use ox_core::prompt::PromptSection;
use ox_core::trust::TrustDecision;

pub(in crate::workspace) async fn collect_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
) -> Vec<PromptSection> {
    let by_plugin = collect_plugin_prompt_sections_by_plugin(plugins, workdir, trust).await;
    flatten_plugin_prompt_sections(plugins, &by_plugin)
}

pub(crate) async fn collect_plugin_prompt_sections_by_plugin(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
) -> HashMap<String, Vec<PromptSection>> {
    let params = PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
        trusted: Some(trust == TrustDecision::Allowed),
    };
    let mut by_plugin = HashMap::with_capacity(plugins.len());
    for client in plugins {
        let name = client.manifest().name.clone();
        let plugin_sections = match client.prompt_sections(&params).await {
            Ok(sections) => sections,

            Err(err) => {
                tracing::warn!(
                    plugin = %name,
                    error = %err,
                    "failed to query plugin prompt sections, falling back to manifest"
                );
                client.manifest().prompt_sections.clone()
            }
        };
        by_plugin.insert(name, plugin_sections);
    }
    by_plugin
}

pub(crate) fn flatten_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    by_plugin: &HashMap<String, Vec<PromptSection>>,
) -> Vec<PromptSection> {
    plugins
        .iter()
        .flat_map(|client| {
            by_plugin
                .get(&client.manifest().name)
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}
