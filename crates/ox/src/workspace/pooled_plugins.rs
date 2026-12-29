//! Shared process-global and per-workspace pooled plugin runtime for `ox daemon` and `ox acp`.

use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use anyhow::Result;
use ox_acp::SessionHost;
use ox_core::agent::CancellationToken;
use ox_core::hooks::HookRunner;
use ox_core::plugin::{
    EnqueueDelivery, HostEnqueuePromptParams, PluginClient, PluginConfig, PluginLifecycleEvent,
    PluginNoticeEvent,
};
use ox_core::trust::TrustDecision;
use ox_daemon::{WorkspaceLease, WorkspacePool, WorkspacePoolKey};
use ox_sys::sync::{read_unpoisoned, write_unpoisoned};
use tokio::sync::{Notify, mpsc};

use super::callback::EnqueuePromptFuture;
use super::{
    EnqueuePromptHandler, PluginSpawnInputs, SessionCallbackSet, WorkspaceHostCallback,
    WorkspacePlugins, WorkspaceRuntime, is_daemon_global_plugin, shutdown_plugins, spawn_plugins,
    spawn_plugins_and_hooks,
};

const WORKSPACE_POOL_DRAIN_INTERVAL: Duration = Duration::from_secs(60);
const WORKSPACE_POOL_IDLE_TTL: Duration = Duration::from_secs(300);
const SCHEDULE_PLUGIN_NAME: &str = "schedule";
const ENV_SCHEDULE_SCOPE: &str = "OX_SCHEDULE_SCOPE";
const SCHEDULE_SCOPE_GLOBAL: &str = "global";

/// Host runtime mode controlling process-global plugin scoping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalPluginMode {
    /// Long-lived shared `ox daemon` serving sessions across workspaces.
    Daemon,
    /// Standalone `ox acp` process scoped to a single client connection.
    StandaloneAcp,
}

pub(crate) struct PooledWorkspace {
    workspace_clients: Vec<Arc<PluginClient>>,
    host_callback: Arc<WorkspaceHostCallback>,
}

/// Active plugin handles and workspace lease acquired for a single ACP or daemon session.
pub(crate) struct SessionPluginLease {
    pub(crate) plugins: WorkspacePlugins,
    pub(crate) host_callbacks: SessionCallbackSet,
    pub(crate) lease: WorkspaceLease<PooledWorkspace>,
}

/// Manages process-global plugin singletons alongside a [`WorkspacePool`] of per-workspace plugin
/// sets keyed by canonical working directory, trust state, sandbox policy, plugins, and hooks.
pub(crate) struct PooledWorkspacePlugins {
    mode: GlobalPluginMode,
    global_cb: Arc<WorkspaceHostCallback>,
    base_global_plugins: RwLock<Vec<(PluginConfig, Arc<PluginClient>)>>,
    workspace_pool: Arc<WorkspacePool<PooledWorkspace>>,
    lifecycle_tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
    standing_state_sink: RwLock<Option<(Arc<AtomicUsize>, Arc<Notify>)>>,
    session_host: RwLock<Option<Weak<SessionHost>>>,
}

impl PooledWorkspacePlugins {
    /// Constructs a [`PooledWorkspacePlugins`] runtime without spawning child processes yet so
    /// callers can attach [`SessionHost`] and standing-state sinks before calling
    /// [`Self::start_global_plugins`].
    pub(crate) fn new(
        base_ws: &WorkspaceRuntime,
        mode: GlobalPluginMode,
        lifecycle_tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
    ) -> Self {
        let global_cb = Arc::new(WorkspaceHostCallback::new(
            base_ws.workdir.clone(),
            Arc::clone(&base_ws.wire),
            base_ws.runtime.model.wire_model.clone(),
            None,
            None,
        ));
        Self {
            mode,
            global_cb,
            base_global_plugins: RwLock::new(Vec::new()),
            workspace_pool: Arc::new(WorkspacePool::new()),
            lifecycle_tx,
            standing_state_sink: RwLock::new(None),
            session_host: RwLock::new(None),
        }
    }

    /// Spawns enabled process-global plugins once for the lifetime of the host process.
    pub(crate) async fn start_global_plugins(&self, base_ws: &WorkspaceRuntime) -> Result<()> {
        let referenced_auth = &base_ws.runtime.extensions.referenced_auth_plugins;
        let global_plugin_configs = select_global_plugin_configs(
            &base_ws.runtime.extensions.plugins,
            referenced_auth,
            self.mode,
        );
        let spawn_global_configs = prepare_global_spawn_configs(&global_plugin_configs, self.mode);
        let global_clients = spawn_plugins(
            &spawn_global_configs,
            None,
            Arc::clone(&self.global_cb),
            Some(&self.lifecycle_tx),
        )
        .await?;
        let global_hooks = HookRunner::new(Vec::new()).with_plugins(global_clients.clone());
        self.global_cb.set_hooks(global_hooks);
        base_ws
            .runtime
            .auth_registry
            .sync_from_clients(&global_clients);
        // Keep the unmodified `PluginConfig` as the equality key so `partition_session_plugins`
        // matches every workspace's `"schedule"` config without spawning per-workspace duplicates.
        *write_unpoisoned(&self.base_global_plugins) = global_plugin_configs
            .into_iter()
            .zip(global_clients)
            .collect();
        Ok(())
    }

    /// Attaches a shared standing-hooks liveness counter and activity notifier (such as
    /// [`ox_daemon::DaemonServer::active_standing_hooks_counter`] /
    /// [`ox_daemon::DaemonServer::activity_notify`]) to global and subsequently pooled workspace
    /// plugin callbacks.
    pub(crate) fn set_standing_state_sink(&self, counter: Arc<AtomicUsize>, notify: Arc<Notify>) {
        self.global_cb
            .attach_shared_standing_hooks(Arc::clone(&counter), Arc::clone(&notify));
        *write_unpoisoned(&self.standing_state_sink) = Some((counter, notify));
    }

    /// Attaches a [`SessionHost`]-backed `host/enqueue_prompt` handler and `host/notice` forwarder
    /// to global and subsequently pooled workspace plugin callbacks.
    pub(crate) fn attach_session_host(&self, host: &Arc<SessionHost>) {
        let weak_host = Arc::downgrade(host);
        self.global_cb
            .set_enqueue_prompt_handler(Some(session_host_enqueue_handler(
                weak_host.clone(),
                None,
            )));
        self.global_cb
            .set_notice_sender(Some(spawn_session_host_notice_forwarder(
                weak_host.clone(),
                None,
            )));
        *write_unpoisoned(&self.session_host) = Some(weak_host);
    }

    /// Spawns a background task that periodically evicts idle workspace plugin pools until
    /// `shutdown` is cancelled.
    pub(crate) fn spawn_drain_task(
        &self,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let pool = Arc::clone(&self.workspace_pool);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(WORKSPACE_POOL_DRAIN_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        for pooled in pool.drain_idle(WORKSPACE_POOL_IDLE_TTL) {
                            shutdown_plugins(&pooled.workspace_clients).await;
                        }
                    }
                }
            }
        })
    }

    /// Acquires a pooled plugin lease and combined session handles for `canonical_workdir`.
    pub(crate) async fn acquire_session_plugins(
        &self,
        ws: &WorkspaceRuntime,
        canonical_workdir: &Path,
        trust: TrustDecision,
        effective_plugins: &[PluginConfig],
    ) -> Result<SessionPluginLease> {
        let (shared_globals, pooled_plugin_configs) = {
            let base_globals = read_unpoisoned(&self.base_global_plugins);
            partition_session_plugins(effective_plugins, &base_globals)
        };
        let lease = self
            .acquire_workspace_lease(ws, canonical_workdir, trust, pooled_plugin_configs)
            .await?;

        let mut combined_clients =
            Vec::with_capacity(shared_globals.len() + lease.get().workspace_clients.len());
        combined_clients.extend(shared_globals.iter().cloned());
        combined_clients.extend(lease.get().workspace_clients.iter().cloned());
        ws.runtime
            .auth_registry
            .sync_from_clients(&combined_clients);
        let hook_runner = HookRunner::new(ws.runtime.extensions.hooks.clone())
            .with_plugins(combined_clients.clone());
        let host_callbacks = if shared_globals.is_empty() {
            SessionCallbackSet::single(Arc::clone(&lease.get().host_callback))
        } else {
            SessionCallbackSet::from_callbacks([
                Arc::clone(&lease.get().host_callback),
                Arc::clone(&self.global_cb),
            ])
        };

        Ok(SessionPluginLease {
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&lease.get().host_callback),
                hook_runner,
                clients: combined_clients,
            },
            host_callbacks,
            lease,
        })
    }

    /// Drains all pooled workspace plugins and shuts down every pooled and global plugin client.
    pub(crate) async fn shutdown(&self) {
        let mut all_clients: Vec<Arc<PluginClient>> = self
            .workspace_pool
            .drain_all()
            .into_iter()
            .flat_map(|pooled| pooled.workspace_clients.clone())
            .collect();
        all_clients.extend(
            write_unpoisoned(&self.base_global_plugins)
                .drain(..)
                .map(|(_, client)| client),
        );
        shutdown_plugins(&all_clients).await;
    }

    async fn acquire_workspace_lease(
        &self,
        ws: &WorkspaceRuntime,
        canonical_workdir: &Path,
        trust: TrustDecision,
        pooled_plugin_configs: Vec<PluginConfig>,
    ) -> Result<WorkspaceLease<PooledWorkspace>> {
        let sandbox_spec = ws.runtime.extensions.sandbox.resolve(canonical_workdir);
        let pool_key = WorkspacePoolKey::new(
            canonical_workdir.to_path_buf(),
            trust,
            &sandbox_spec,
            &pooled_plugin_configs,
            &ws.runtime.extensions.hooks,
        )?;

        let model_resolver = ws.runtime.build_model_resolver(Arc::clone(&ws.wire), None);
        let hooks = ws.runtime.extensions.hooks.clone();
        let wire_for_pool = Arc::clone(&ws.wire);
        let wire_model_for_pool = ws.runtime.model.wire_model.clone();
        let workdir_for_pool = canonical_workdir.to_path_buf();
        let lifecycle_tx = self.lifecycle_tx.clone();
        let standing_state_sink = read_unpoisoned(&self.standing_state_sink).clone();
        let session_host = read_unpoisoned(&self.session_host).clone();

        self.workspace_pool
            .acquire_with_standing_hooks(pool_key, move |workspace_standing_hooks| async move {
                let (host_callback, _hook_runner, workspace_clients) =
                    spawn_plugins_and_hooks(PluginSpawnInputs {
                        workdir: &workdir_for_pool,
                        plugin_workdir: Some(&workdir_for_pool),
                        plugins: &pooled_plugin_configs,
                        hooks,
                        wire: &wire_for_pool,
                        wire_model: &wire_model_for_pool,
                        model_resolver: Some(model_resolver),
                        hint_tx: None,
                        lifecycle_tx: Some(lifecycle_tx),
                        task_event_tx: None,
                    })
                    .await?;
                host_callback.set_trusted(Some(trust == TrustDecision::Allowed));
                host_callback.attach_workspace_standing_hooks(workspace_standing_hooks);
                if let Some((counter, notify)) = standing_state_sink {
                    host_callback.attach_shared_standing_hooks(counter, notify);
                }
                if let Some(weak_host) = session_host {
                    let weak_cb = Arc::downgrade(&host_callback);
                    let handler =
                        session_host_enqueue_handler(weak_host.clone(), Some(weak_cb.clone()));
                    host_callback.set_enqueue_prompt_handler(Some(handler));
                    host_callback.set_notice_sender(Some(spawn_session_host_notice_forwarder(
                        weak_host,
                        Some(weak_cb),
                    )));
                }
                Ok(PooledWorkspace {
                    workspace_clients,
                    host_callback,
                })
            })
            .await
    }
}

fn is_global_plugin_for_mode(name: &str, mode: GlobalPluginMode) -> bool {
    if name == SCHEDULE_PLUGIN_NAME && mode == GlobalPluginMode::StandaloneAcp {
        return false;
    }
    is_daemon_global_plugin(name)
}

fn select_global_plugin_configs(
    plugins: &[PluginConfig],
    referenced_auth: &[String],
    mode: GlobalPluginMode,
) -> Vec<PluginConfig> {
    plugins
        .iter()
        .filter(|p| {
            p.is_enabled()
                && (is_global_plugin_for_mode(&p.name, mode)
                    || referenced_auth.iter().any(|name| name == &p.name))
        })
        .cloned()
        .collect()
}

fn prepare_global_spawn_configs(
    configs: &[PluginConfig],
    mode: GlobalPluginMode,
) -> Vec<PluginConfig> {
    configs
        .iter()
        .map(|cfg| {
            let mut spawned = cfg.clone();
            if mode == GlobalPluginMode::Daemon && spawned.name == SCHEDULE_PLUGIN_NAME {
                _ = spawned
                    .env
                    .entry(ENV_SCHEDULE_SCOPE.to_owned())
                    .or_insert_with(|| SCHEDULE_SCOPE_GLOBAL.to_owned());
            }
            spawned
        })
        .collect()
}

pub(super) fn session_host_enqueue_handler(
    host: Weak<SessionHost>,
    workspace_scope: Option<Weak<WorkspaceHostCallback>>,
) -> EnqueuePromptHandler {
    Arc::new(
        move |params: HostEnqueuePromptParams| -> EnqueuePromptFuture {
            let host = host.clone();
            let workspace_scope = workspace_scope.clone();
            Box::pin(async move {
                let Some(host) = host.upgrade() else {
                    return Ok(EnqueueDelivery::SessionNotFound);
                };
                let Some(session_id) = params.session_id.as_deref() else {
                    return Ok(EnqueueDelivery::SessionNotFound);
                };
                if let Some(scope) = workspace_scope {
                    let Some(callback) = scope.upgrade() else {
                        return Ok(EnqueueDelivery::SessionNotFound);
                    };
                    if !callback.has_session(session_id) {
                        return Ok(EnqueueDelivery::SessionNotFound);
                    }
                }
                Ok(host
                    .enqueue_prompt(
                        session_id,
                        params.prompt,
                        params.source,
                        params.wake_if_idle,
                    )
                    .await)
            })
        },
    )
}

pub(super) fn spawn_session_host_notice_forwarder(
    host: Weak<SessionHost>,
    workspace_scope: Option<Weak<WorkspaceHostCallback>>,
) -> mpsc::UnboundedSender<PluginNoticeEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PluginNoticeEvent>();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let Some(host) = host.upgrade() else {
                break;
            };
            let target_session = event.params.session_id.as_deref();
            match &workspace_scope {
                Some(scope) => {
                    let Some(callback) = scope.upgrade() else {
                        break;
                    };
                    let session_ids = callback.registered_session_ids();
                    if let Some(target_sid) = target_session {
                        if session_ids.iter().any(|sid| sid == target_sid) {
                            let target = [target_sid.to_owned()];
                            host.publish_plugin_notice(Some(&target), &event);
                        }
                    } else if !session_ids.is_empty() {
                        host.publish_plugin_notice(Some(&session_ids), &event);
                    }
                }
                None => {
                    if let Some(target_sid) = target_session {
                        let target = [target_sid.to_owned()];
                        host.publish_plugin_notice(Some(&target), &event);
                    } else {
                        host.publish_plugin_notice(None, &event);
                    }
                }
            }
        }
    });
    tx
}

/// Splits effective workspace plugins into unchanged process-global singletons and workspace-pooled
/// plugin configs. Disabled plugins are omitted, and global plugins whose config differs from
/// startup are pooled per workspace config hash.
pub(crate) fn partition_session_plugins<C: Clone>(
    effective_plugins: &[PluginConfig],
    base_globals: &[(PluginConfig, C)],
) -> (Vec<C>, Vec<PluginConfig>) {
    let mut shared_globals = Vec::new();
    let mut pooled_configs = Vec::new();

    for cfg in effective_plugins {
        if !cfg.is_enabled() {
            continue;
        }
        if let Some((_, client)) = base_globals.iter().find(|(base_cfg, _)| base_cfg == cfg) {
            shared_globals.push(client.clone());
            continue;
        }
        pooled_configs.push(cfg.clone());
    }

    (shared_globals, pooled_configs)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ox_core::plugin::PluginConfig;
    use serde_json::{Value, json};

    use super::{
        ENV_SCHEDULE_SCOPE, GlobalPluginMode, SCHEDULE_SCOPE_GLOBAL, partition_session_plugins,
        prepare_global_spawn_configs, select_global_plugin_configs,
    };

    #[test]
    fn global_schedule_selection_and_env_scoping_differ_between_daemon_and_standalone_acp() {
        let schedule = PluginConfig {
            name: "schedule".to_owned(),
            command: vec!["ox-plugin-schedule".to_owned()],
            enabled: Some(true),
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        let custom_schedule = PluginConfig {
            env: BTreeMap::from([(ENV_SCHEDULE_SCOPE.to_owned(), "workspace".to_owned())]),
            ..schedule.clone()
        };
        let stats = PluginConfig {
            name: "stats".to_owned(),
            command: vec!["ox-plugin-stats".to_owned()],
            enabled: Some(true),
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let all = [schedule.clone(), stats.clone()];
        let daemon_selected = select_global_plugin_configs(&all, &[], GlobalPluginMode::Daemon);
        assert_eq!(daemon_selected, vec![schedule.clone(), stats.clone()]);

        // Standalone ACP keeps `schedule` out of process-global plugins so each workspace pools
        // its own schedule instance in that workspace's canonical working directory.
        let acp_selected = select_global_plugin_configs(&all, &[], GlobalPluginMode::StandaloneAcp);
        assert_eq!(acp_selected, vec![stats.clone()]);
        let acp_globals = vec![(stats.clone(), "global-stats")];
        let (acp_shared, acp_pooled) = partition_session_plugins(&all, &acp_globals);
        assert_eq!(acp_shared, vec!["global-stats"]);
        assert_eq!(acp_pooled, vec![schedule.clone()]);

        let daemon_spawns = prepare_global_spawn_configs(
            &[schedule.clone(), custom_schedule, stats],
            GlobalPluginMode::Daemon,
        );
        assert_eq!(
            daemon_spawns[0]
                .env
                .get(ENV_SCHEDULE_SCOPE)
                .map(String::as_str),
            Some(SCHEDULE_SCOPE_GLOBAL)
        );
        assert_eq!(
            daemon_spawns[1]
                .env
                .get(ENV_SCHEDULE_SCOPE)
                .map(String::as_str),
            Some("workspace")
        );
        assert!(!daemon_spawns[2].env.contains_key(ENV_SCHEDULE_SCOPE));

        let acp_spawns = prepare_global_spawn_configs(
            std::slice::from_ref(&schedule),
            GlobalPluginMode::StandaloneAcp,
        );
        assert!(!acp_spawns[0].env.contains_key(ENV_SCHEDULE_SCOPE));

        // Retaining the unmodified config in `base_global_plugins` lets workspace configs match.
        let base_globals = vec![(schedule.clone(), "global-schedule")];
        let (shared, pooled) = partition_session_plugins(&[schedule], &base_globals);
        assert_eq!(shared, vec!["global-schedule"]);
        assert_eq!(pooled, Vec::new());
    }

    #[test]
    fn partition_session_plugins_respects_disabled_and_overridden_global_plugins() {
        let make_plugin = |name: &str, enabled: Option<bool>, config: Value| PluginConfig {
            name: name.to_owned(),
            command: vec![format!("ox-plugin-{name}")],
            enabled,
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config,
        };

        let base_compaction = make_plugin("compaction", Some(true), Value::Null);
        let base_stats = make_plugin("stats", Some(true), Value::Null);
        let base_memory = make_plugin("memory", Some(true), Value::Null);
        let base_globals = vec![
            (base_compaction.clone(), "global-compaction"),
            (base_stats, "global-stats"),
            (base_memory, "global-memory"),
        ];

        // Workspace keeps compaction unchanged, overrides stats config, explicitly disables memory,
        // and includes workspace-scoped tools.
        let overridden_stats = make_plugin(
            "stats",
            Some(true),
            json!({ "db_path": "/custom/stats.db" }),
        );
        let disabled_memory = make_plugin("memory", Some(false), Value::Null);
        let tools = make_plugin("tools", Some(true), Value::Null);
        let effective = vec![
            base_compaction,
            overridden_stats.clone(),
            disabled_memory,
            tools.clone(),
        ];

        let (shared, pooled) = partition_session_plugins(&effective, &base_globals);
        assert_eq!(shared, vec!["global-compaction"]);
        assert_eq!(pooled, vec![overridden_stats, tools]);
    }
}
