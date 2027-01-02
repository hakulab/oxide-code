//! Plugin prompt section collection and flattening.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::join_all;
use ox_core::plugin::{PluginClient, PromptSectionsParams, PromptSectionsResult};
use ox_core::prompt::PromptSection;
use ox_core::trust::TrustDecision;

pub(in crate::workspace) async fn collect_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
    pinned_context: &[String],
) -> (Vec<PromptSection>, Vec<String>) {
    let results = query_all_plugin_prompt_sections(plugins, workdir, trust, pinned_context).await;
    let mut sections = Vec::new();
    let mut context_tags = Vec::new();
    for (_, result) in results {
        sections.extend(result.sections);
        context_tags.extend(result.context_tags);
    }
    (sections, context_tags)
}

pub(crate) async fn collect_plugin_prompt_sections_by_plugin(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
    pinned_context: &[String],
) -> (BTreeMap<String, Vec<PromptSection>>, Vec<String>) {
    let results = query_all_plugin_prompt_sections(plugins, workdir, trust, pinned_context).await;
    let mut by_plugin = BTreeMap::new();
    let mut context_tags = Vec::new();
    for (name, result) in results {
        by_plugin.insert(name, result.sections);
        context_tags.extend(result.context_tags);
    }
    (by_plugin, context_tags)
}

async fn query_all_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
    pinned_context: &[String],
) -> Vec<(String, PromptSectionsResult)> {
    let params = prompt_sections_params(workdir, trust, pinned_context);
    join_all(plugins.iter().map(|client| {
        let params = &params;
        async move {
            let name = client.manifest().name.clone();
            let result = query_plugin_prompt_sections(client, params).await;
            (name, result)
        }
    }))
    .await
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

fn prompt_sections_params(
    workdir: &Path,
    trust: TrustDecision,
    pinned_context: &[String],
) -> PromptSectionsParams {
    PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
        trusted: Some(trust == TrustDecision::Allowed),
        pinned_context: pinned_context.to_vec(),
    }
}

async fn query_plugin_prompt_sections(
    client: &PluginClient,
    params: &PromptSectionsParams,
) -> PromptSectionsResult {
    match client.prompt_sections(params).await {
        Ok(result) => result,

        Err(err) => {
            let name = client.manifest().name.clone();
            tracing::warn!(
                plugin = %name,
                error = %err,
                "failed to query plugin prompt sections, falling back to manifest"
            );
            PromptSectionsResult {
                sections: client.manifest().prompt_sections.clone(),
                context_tags: Vec::new(),
            }
        }
    }
}
