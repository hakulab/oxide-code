//! Shared process-global and per-workspace pooled plugin runtime for `ox daemon` and `ox acp`.

use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use anyhow::{Result, bail};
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
use tokio::sync::{Notify, mpsc, watch};

use super::callback::EnqueuePromptFuture;
use super::{
    EnqueuePromptHandler, PluginSpawnInputs, SessionCallbackSet, WorkspaceHostCallback,
    WorkspacePlugins, WorkspaceRuntime, is_daemon_global_plugin, shutdown_plugins, spawn_plugins,
    spawn_plugins_and_hooks,
};

const WORKSPACE_POOL_DRAIN_INTERVAL: Duration = Duration::from_secs(60);
const WORKSPACE_POOL_IDLE_TTL: Duration = Duration::from_mins(15);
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobalPluginsState {
    Starting,
    Ready,
    Failed(String),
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
    global_plugins_state: watch::Sender<GlobalPluginsState>,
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
        let (global_plugins_state, _) = watch::channel(GlobalPluginsState::Starting);
        Self {
            mode,
            global_cb,
            base_global_plugins: RwLock::new(Vec::new()),
            global_plugins_state,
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
        let global_clients = match spawn_plugins(
            &spawn_global_configs,
            None,
            Arc::clone(&self.global_cb),
            Some(&self.lifecycle_tx),
        )
        .await
        {
            Ok(clients) => clients,
            Err(err) => {
                _ = self
                    .global_plugins_state
                    .send_replace(GlobalPluginsState::Failed(format!("{err:#}")));
                return Err(err);
            }
        };
        let global_hooks = HookRunner::new(Vec::new()).with_plugins(global_clients.clone());
        self.global_cb.set_hooks(global_hooks);
        base_ws
            .runtime
            .auth_registry
            .sync_from_clients(&global_clients);
        let count = global_plugin_configs.len();
        let started_plugins = global_plugin_configs
            .iter()
            .map(|cfg| cfg.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        // Keep the unmodified `PluginConfig` as the equality key so `partition_session_plugins`
        // matches every workspace's `"schedule"` config without spawning per-workspace duplicates.
        *write_unpoisoned(&self.base_global_plugins) = global_plugin_configs
            .into_iter()
            .zip(global_clients)
            .collect();
        _ = self
            .global_plugins_state
            .send_replace(GlobalPluginsState::Ready);
        tracing::info!(count, plugins = %started_plugins, "started global plugins");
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

    /// Canonicalizes `workdir`, resolves workspace plugins for that canonical path, and acquires a
    /// pooled plugin lease for the session.
    pub(crate) async fn acquire_session_plugins_for_workdir(
        &self,
        ws: &WorkspaceRuntime,
        workdir: &Path,
        trust: TrustDecision,
    ) -> Result<SessionPluginLease> {
        let canonical_workdir =
            ox_sys::fs::canonicalize_best_effort(workdir).unwrap_or_else(|| workdir.to_path_buf());
        let effective_plugins = ws
            .runtime
            .extensions
            .resolve_plugins_for_workdir(&canonical_workdir, trust)?;
        self.acquire_session_plugins(ws, &canonical_workdir, trust, &effective_plugins)
            .await
    }

    /// Acquires a pooled plugin lease and combined session handles for `canonical_workdir`.
    async fn acquire_session_plugins(
        &self,
        ws: &WorkspaceRuntime,
        canonical_workdir: &Path,
        trust: TrustDecision,
        effective_plugins: &[PluginConfig],
    ) -> Result<SessionPluginLease> {
        self.wait_for_global_plugins_ready().await?;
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
        self.global_plugins_state.send_if_modified(|state| {
            if *state == GlobalPluginsState::Starting {
                *state = GlobalPluginsState::Failed(
                    "plugin pool shut down before global plugins started".to_owned(),
                );
                true
            } else {
                false
            }
        });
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

    async fn wait_for_global_plugins_ready(&self) -> Result<()> {
        let mut rx = self.global_plugins_state.subscribe();
        loop {
            match rx.borrow_and_update().clone() {
                GlobalPluginsState::Ready => return Ok(()),
                GlobalPluginsState::Failed(reason) => {
                    bail!("global plugins failed to start: {reason}");
                }
                GlobalPluginsState::Starting => {}
            }
            if rx.changed().await.is_err() {
                bail!("global plugin pool dropped before startup completed");
            }
        }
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

fn is_global_plugin_for_mode(name: &str, mode: GlobalPluginMode) -> bool {
    if name == SCHEDULE_PLUGIN_NAME && mode == GlobalPluginMode::StandaloneAcp {
        return false;
    }
    is_daemon_global_plugin(name)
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
                        params.steer_if_busy,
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
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use indoc::formatdoc;
    use ox_core::plugin::PluginConfig;
    use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};
    use ox_core::trust::TrustDecision;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::{
        ENV_SCHEDULE_SCOPE, GlobalPluginMode, PooledWorkspacePlugins, SCHEDULE_SCOPE_GLOBAL,
        partition_session_plugins, prepare_global_spawn_configs, select_global_plugin_configs,
    };
    use crate::test_support::{DISABLE_OFFICIAL_PLUGINS_TOML, mock_plugin_command};
    use crate::workspace::{ResolveWorkspaceOptions, WorkspaceRuntime};
    use crate::{ProviderArgs, WorkspaceArgs};

    #[tokio::test]
    async fn acquire_session_plugins_waits_for_global_plugins_and_sets_child_workdir() {
        let dir = TempDir::new().expect("create temp dir");
        let base_dir = dir.path().join("base");
        let workspace_dir = dir.path().join("workspace-child");
        std::fs::create_dir_all(&base_dir).expect("create base dir");
        std::fs::create_dir_all(&workspace_dir).expect("create workspace dir");
        let canonical_ws = std::fs::canonicalize(&workspace_dir).expect("canonicalize workspace");
        let pwd_log = dir.path().join("pwd.log");

        let base_ws = resolve_test_workspace(dir.path(), &base_dir).await;
        let ws = Arc::new(resolve_test_workspace(dir.path(), &workspace_dir).await);
        let (lifecycle_tx, _lifecycle_rx) = mpsc::unbounded_channel();
        let pooled = Arc::new(PooledWorkspacePlugins::new(
            &base_ws,
            GlobalPluginMode::Daemon,
            lifecycle_tx,
        ));

        let effective_plugins = vec![PluginConfig {
            name: "pwd-plugin".to_owned(),
            command: mock_plugin_command("pwd", &[&pwd_log]),
            enabled: Some(true),
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        }];

        let pooled_for_task = Arc::clone(&pooled);
        let ws_for_task = Arc::clone(&ws);
        let canonical_for_task = canonical_ws.clone();
        let mut acquire_task = tokio::spawn(async move {
            pooled_for_task
                .acquire_session_plugins(
                    &ws_for_task,
                    &canonical_for_task,
                    TrustDecision::Allowed,
                    &effective_plugins,
                )
                .await
        });

        // `acquire_session_plugins` must wait until `start_global_plugins` completes.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut acquire_task)
                .await
                .is_err(),
            "acquire_session_plugins must remain gated while global plugins are starting"
        );
        assert!(
            !pwd_log.exists(),
            "workspace plugin must not spawn before global plugins become ready"
        );

        pooled
            .start_global_plugins(&base_ws)
            .await
            .expect("start global plugins");

        let lease = tokio::time::timeout(Duration::from_secs(5), acquire_task)
            .await
            .expect("acquire_session_plugins completes once global plugins are ready")
            .expect("join acquire task")
            .expect("acquire_session_plugins ok");
        assert_eq!(lease.plugins.clients.len(), 1);
        let recorded = std::fs::read_to_string(&pwd_log).expect("read pwd log");
        assert_eq!(recorded.trim(), canonical_ws.display().to_string());

        drop(lease);
        pooled.shutdown().await;

        // Also verify readiness transitions persist when `start_global_plugins` finishes with no
        // active waiters subscribed yet.
        let (lifecycle_tx2, _lifecycle_rx2) = mpsc::unbounded_channel();
        let pooled_after_ready =
            PooledWorkspacePlugins::new(&base_ws, GlobalPluginMode::Daemon, lifecycle_tx2);
        pooled_after_ready
            .start_global_plugins(&base_ws)
            .await
            .expect("start global plugins without waiters");
        let lease_after = tokio::time::timeout(
            Duration::from_secs(5),
            pooled_after_ready.acquire_session_plugins(
                &ws,
                &canonical_ws,
                TrustDecision::Allowed,
                &[],
            ),
        )
        .await
        .expect("acquire after ready completes immediately")
        .expect("acquire after ready ok");
        drop(lease_after);
        pooled_after_ready.shutdown().await;
    }

    #[tokio::test]
    async fn acquire_session_plugins_fails_when_global_plugins_fail_to_start() {
        let dir = TempDir::new().expect("create temp dir");
        let base_dir = dir.path().join("base");
        std::fs::create_dir_all(&base_dir).expect("create base dir");
        let canonical_base = std::fs::canonicalize(&base_dir).expect("canonicalize base");

        let mut base_ws = resolve_test_workspace(dir.path(), &base_dir).await;
        let mut failing_cmd = mock_plugin_command("init_steps", &[]);
        failing_cmd.push("--fail".to_owned());
        failing_cmd.push("global init failed".to_owned());
        base_ws.runtime.extensions.plugins = vec![PluginConfig {
            name: "stats".to_owned(),
            command: failing_cmd,
            enabled: Some(true),
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: Value::Null,
        }];

        let (lifecycle_tx, _lifecycle_rx) = mpsc::unbounded_channel();
        let pooled = Arc::new(PooledWorkspacePlugins::new(
            &base_ws,
            GlobalPluginMode::Daemon,
            lifecycle_tx,
        ));
        let ws = Arc::new(resolve_test_workspace(dir.path(), &base_dir).await);
        let pooled_for_task = Arc::clone(&pooled);
        let ws_for_task = Arc::clone(&ws);
        let canonical_for_task = canonical_base.clone();
        let acquire_task = tokio::spawn(async move {
            pooled_for_task
                .acquire_session_plugins(
                    &ws_for_task,
                    &canonical_for_task,
                    TrustDecision::Allowed,
                    &[],
                )
                .await
        });

        let start_err = pooled
            .start_global_plugins(&base_ws)
            .await
            .expect_err("broken global plugin must fail startup");
        let start_err_text = format!("{start_err:#}");
        assert!(
            start_err_text.contains("stats") || start_err_text.contains("global init failed"),
            "unexpected start error: {start_err_text}"
        );

        let Err(acquire_err) = tokio::time::timeout(Duration::from_secs(5), acquire_task)
            .await
            .expect("acquire waiter must unblock on failure")
            .expect("join acquire task")
        else {
            panic!("acquire_session_plugins must surface global startup failure");
        };
        let acquire_err_text = format!("{acquire_err:#}");
        assert!(
            acquire_err_text.contains("global plugins failed to start"),
            "unexpected acquire error: {acquire_err_text}"
        );

        let Err(late_err) = pooled
            .acquire_session_plugins(&ws, &canonical_base, TrustDecision::Allowed, &[])
            .await
        else {
            panic!("subsequent acquire_session_plugins must also observe failure");
        };
        let late_err_text = format!("{late_err:#}");
        assert!(
            late_err_text.contains("global plugins failed to start"),
            "unexpected late acquire error: {late_err_text}"
        );

        pooled.shutdown().await;
    }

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

    #[tokio::test]
    async fn acquire_session_plugins_for_workdir_canonicalizes_symlinked_workdir() {
        let dir = TempDir::new().expect("tempdir");
        let real_dir = dir.path().join("real-repo");
        let link_dir = dir.path().join("link-repo");
        std::fs::create_dir_all(&real_dir).expect("create real_dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("create symlink");
        let pwd_log = dir.path().join("tools-pwd.log");
        let tools_plugin = PluginConfig {
            name: "tools".to_owned(),
            command: mock_plugin_command("pwd", &[&pwd_log]),
            enabled: Some(true),
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let mut base_ws = resolve_test_workspace(dir.path(), &real_dir).await;
        base_ws.runtime.extensions.configured_plugins = vec![tools_plugin.clone()];
        base_ws.runtime.extensions.plugins = base_ws
            .runtime
            .extensions
            .resolve_plugins_for_workdir(&real_dir, TrustDecision::Allowed)
            .expect("resolve real plugins");

        let (lifecycle_tx, _lifecycle_rx) = mpsc::unbounded_channel();
        let pooled = Arc::new(PooledWorkspacePlugins::new(
            &base_ws,
            GlobalPluginMode::Daemon,
            lifecycle_tx,
        ));
        pooled
            .start_global_plugins(&base_ws)
            .await
            .expect("start global plugins");

        let mut ws_via_link = resolve_test_workspace(dir.path(), &link_dir).await;
        ws_via_link.runtime.extensions.configured_plugins = vec![tools_plugin];
        // Pre-populate `ws_via_link.runtime.extensions.plugins` against the non-canonical symlink
        // path so bypassing `resolve_plugins_for_workdir(&canonical_workdir, ..)` produces a
        // mismatched sandbox config and a distinct pooled workspace entry.
        ws_via_link.runtime.extensions.plugins = ws_via_link
            .runtime
            .extensions
            .resolve_plugins_for_workdir(&link_dir, TrustDecision::Allowed)
            .expect("resolve link plugins");

        let lease_via_real = pooled
            .acquire_session_plugins_for_workdir(&base_ws, &real_dir, TrustDecision::Allowed)
            .await
            .expect("acquire for real path");
        let lease_via_link = pooled
            .acquire_session_plugins_for_workdir(&ws_via_link, &link_dir, TrustDecision::Allowed)
            .await
            .expect("acquire for symlink path");

        assert!(
            Arc::ptr_eq(
                &lease_via_real.plugins.host_callback,
                &lease_via_link.plugins.host_callback,
            ),
            "real and symlinked working directories must resolve to the same canonical pooled workspace entry"
        );
        assert_eq!(lease_via_real.plugins.clients.len(), 1);
        assert_eq!(lease_via_link.plugins.clients.len(), 1);

        drop(lease_via_real);
        drop(lease_via_link);
        pooled.shutdown().await;
    }

    async fn resolve_test_workspace(root: &Path, workdir: &Path) -> WorkspaceRuntime {
        let key_file = root.join("api.key");
        if !key_file.exists() {
            std::fs::write(&key_file, "test-api-key\n").expect("write api key");
        }
        let config_path = root.join("ox.toml");
        if !config_path.exists() {
            let key_path = key_file.display();
            std::fs::write(
                &config_path,
                formatdoc! {r#"
                    default_model = "fast"

                    [providers.{TEST_PROVIDER}]
                    wire = "openai"
                    api_key_file = "{key_path}"

                    [models.fast]
                    provider = "{TEST_PROVIDER}"
                    model = "{TEST_MODEL}"

                    {DISABLE_OFFICIAL_PLUGINS_TOML}
                "#},
            )
            .expect("write config");
        }
        let args = WorkspaceArgs {
            provider: ProviderArgs {
                config: Some(config_path),
                ..ProviderArgs::default()
            },
            cwd: Some(workdir.to_path_buf()),
            max_turns: None,
            trust: true,
            mode: None,
        };
        WorkspaceRuntime::resolve(
            &args,
            None,
            ResolveWorkspaceOptions {
                bundled_package_dirs: Some(Vec::new()),
                ..ResolveWorkspaceOptions::default()
            },
        )
        .await
        .expect("resolve test workspace")
    }
}
