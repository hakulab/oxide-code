//! Plugin process spawning and shutdown lifecycle.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use futures_util::future::join_all;
use ox_core::client::Wire;
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::plugin::{
    HostCallback, PluginClient, PluginConfig, PluginError, PluginHint, PluginLifecycleEvent,
    PluginTaskEvent,
};
use ox_core::subagent::ModelResolver;
use tokio::sync::mpsc;

use crate::workspace::callback::{ScopedHostCallback, WorkspaceHostCallback};

pub(crate) struct PluginSpawnInputs<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) plugins: &'a [PluginConfig],
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
    pub(crate) hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    pub(crate) lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    pub(crate) task_event_tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
}

pub(crate) async fn spawn_plugins_and_hooks(
    inputs: PluginSpawnInputs<'_>,
) -> Result<(
    Arc<WorkspaceHostCallback>,
    HookRunner,
    Vec<Arc<PluginClient>>,
)> {
    let callback = Arc::new(
        WorkspaceHostCallback::new(
            inputs.workdir.to_path_buf(),
            Arc::clone(inputs.wire),
            inputs.wire_model.to_owned(),
            inputs.model_resolver,
            inputs.hint_tx,
        )
        .with_task_event_sender(inputs.task_event_tx),
    );
    let clients = spawn_plugins(
        inputs.plugins,
        Arc::clone(&callback),
        inputs.lifecycle_tx.as_ref(),
    )
    .await?;
    let hook_runner = HookRunner::new(inputs.hooks).with_plugins(clients.clone());
    callback.set_hooks(hook_runner.clone());
    Ok((callback, hook_runner, clients))
}

pub(super) async fn spawn_plugins(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());

    for plugin_cfg in plugins {
        if !plugin_cfg.is_enabled() {
            continue;
        }
        match spawn_single_plugin(plugin_cfg, &callback, lifecycle_tx).await {
            Ok(client) => clients.push(client),

            Err(err) => {
                shutdown_plugins(&clients).await;
                return Err(err)
                    .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name));
            }
        }
    }

    Ok(clients)
}

pub(in crate::workspace) async fn spawn_plugins_best_effort(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> (Vec<(String, Arc<PluginClient>)>, Vec<(String, String)>) {
    let enabled: Vec<&PluginConfig> = plugins
        .iter()
        .filter(|plugin_cfg| plugin_cfg.is_enabled())
        .collect();
    let results = join_all(enabled.into_iter().map(|plugin_cfg| {
        let callback = Arc::clone(&callback);
        async move {
            let outcome = spawn_single_plugin(plugin_cfg, &callback, lifecycle_tx).await;
            (plugin_cfg.name.clone(), outcome)
        }
    }))
    .await;

    let mut clients = Vec::with_capacity(results.len());
    let mut failed = Vec::new();
    for (name, outcome) in results {
        match outcome {
            Ok(client) => clients.push((name, client)),

            Err(err) => {
                tracing::warn!(
                    plugin = %name,
                    error = %err,
                    "failed to start plugin"
                );
                failed.push((name, err.to_string()));
            }
        }
    }

    (clients, failed)
}

pub(crate) async fn spawn_single_plugin(
    plugin_cfg: &PluginConfig,
    callback: &Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> Result<Arc<PluginClient>, PluginError> {
    let scoped = Arc::new(ScopedHostCallback::new(
        plugin_cfg.name.clone(),
        Arc::clone(callback),
    ));
    let host_callback: Arc<dyn HostCallback> = Arc::clone(&scoped) as Arc<dyn HostCallback>;
    let mut client = PluginClient::spawn(plugin_cfg, host_callback).await?;
    if let Some(tx) = lifecycle_tx {
        client = client.with_lifecycle_sender(tx.clone());
    }
    scoped.set_manifest_name(client.manifest().name.clone());
    let client = Arc::new(client);
    callback.register_plugin_instance(&client, scoped.instance_id());
    Ok(client)
}

pub(crate) async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    _ = join_all(clients.iter().map(|client| client.shutdown())).await;
}
