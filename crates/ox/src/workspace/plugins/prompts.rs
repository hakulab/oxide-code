//! Plugin prompt section collection and flattening.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::join_all;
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
) -> BTreeMap<String, Vec<PromptSection>> {
    let params = PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
        trusted: Some(trust == TrustDecision::Allowed),
    };
    let entries = join_all(plugins.iter().map(|client| {
        let params = &params;
        async move {
            let name = client.manifest().name.clone();
            let plugin_sections = match client.prompt_sections(params).await {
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
            (name, plugin_sections)
        }
    }))
    .await;

    entries.into_iter().collect()
}

pub(crate) fn update_plugin_prompt_section_cache(
    cache: &mut BTreeMap<String, Vec<PromptSection>>,
    clients: &[Arc<PluginClient>],
    plugin_name: &str,
    refreshed_prompt_sections: Option<Vec<PromptSection>>,
) -> Vec<PromptSection> {
    if let Some(sections) = refreshed_prompt_sections {
        cache.insert(plugin_name.to_owned(), sections);
    } else if let Some(client) = clients
        .iter()
        .find(|client| client.manifest().name == plugin_name)
        && !client
            .negotiated_protocol()
            .capabilities
            .dynamic_prompt_sections
    {
        cache.insert(
            plugin_name.to_owned(),
            client.manifest().prompt_sections.clone(),
        );
    }
    flatten_plugin_prompt_sections(clients, cache)
}

pub(crate) fn flatten_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    by_plugin: &BTreeMap<String, Vec<PromptSection>>,
) -> Vec<PromptSection> {
    plugins
        .iter()
        .flat_map(|client| {
            by_plugin
                .get(&client.manifest().name)
                .cloned()
                .unwrap_or_else(|| client.manifest().prompt_sections.clone())
        })
        .collect()
}
