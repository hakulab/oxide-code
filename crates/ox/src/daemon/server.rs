//! Foreground `ox daemon` server startup, pooled session factory, and lifecycle management.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use ox_acp::{
    AcpConfig, AcpSession, AcpSessionRequest, SessionFactory, SessionHost, SessionHostConfig,
};
use ox_core::agent::CancellationToken;
use ox_core::session::SessionStore;
use ox_daemon::{DaemonConfig, DaemonServer, DaemonServerConfig};
use tokio::sync::mpsc;

use super::canonicalize_or_keep;
use crate::interactive::acp::{AcpSessionOptions, create_session_for_workspace};
use crate::runtime::{
    resolve_config_source, resolve_default_config_path, wait_for_shutdown_signal,
};
use crate::sessions::open_shared_session_store;
use crate::workspace::{
    GlobalPluginMode, PooledWorkspacePlugins, ResolveWorkspaceOptions, SessionPluginLease,
    WorkspaceRuntime, start_peer_session_handle,
};
use crate::{ProviderArgs, WorkspaceArgs};

pub(super) async fn run_daemon_foreground(
    socket_path: PathBuf,
    auto_started: bool,
    daemon_cfg: DaemonConfig,
    config_path: Option<PathBuf>,
    session_db: Option<PathBuf>,
    no_session: bool,
    trust_flag: bool,
) -> Result<()> {
    let base_workspace_args = WorkspaceArgs {
        provider: ProviderArgs {
            config: config_path.clone(),
            ..ProviderArgs::default()
        },
        cwd: None,
        max_turns: None,
        trust: trust_flag,
        mode: None,
    };
    let default_config_path = resolve_default_config_path();
    let effective_config_path =
        resolve_config_source(config_path.clone(), default_config_path.clone())
            .map(|src| canonicalize_or_keep(src.path()));
    let base_ws = WorkspaceRuntime::resolve(
        &base_workspace_args,
        default_config_path,
        ResolveWorkspaceOptions {
            clear_reasoning_effort: true,
            ..ResolveWorkspaceOptions::default()
        },
    )
    .await?;

    let acp_cfg = AcpConfig::from_table(&base_ws.runtime.acp)?;
    let session_store = open_shared_session_store(!no_session, session_db.clone())?;

    let (plugin_lifecycle_tx, plugin_lifecycle_rx) = mpsc::unbounded_channel();
    let pooled_plugins = Arc::new(PooledWorkspacePlugins::new(
        &base_ws,
        GlobalPluginMode::Daemon,
        plugin_lifecycle_tx,
    ));

    let factory = Arc::new(DaemonSessionFactory {
        base_config_path: config_path,
        session_store: session_store.clone(),
        session_db,
        trust_flag,
        pooled_plugins: Arc::clone(&pooled_plugins),
    });

    let mut host_config =
        SessionHostConfig::daemon(base_ws.runtime.extensions.attachments.max_bytes);
    host_config.proxy_client_capabilities = acp_cfg.proxy_client_capabilities;
    host_config.session_store = session_store;
    host_config.detached_permission_policy = daemon_cfg.to_acp_detached_policy();
    host_config.plugin_lifecycle_rx = Some(plugin_lifecycle_rx);

    let host = SessionHost::new(host_config, factory);
    pooled_plugins.attach_session_host(&host);

    let shutdown = CancellationToken::new();
    let idle_timeout = auto_started
        .then(|| daemon_cfg.idle_timeout())
        .filter(|d| !d.is_zero());
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path,
            config_path: effective_config_path,
            auto_started,
            idle_timeout,
            shutdown: shutdown.clone(),
        },
        Arc::clone(&host),
    );
    pooled_plugins.set_standing_state_sink(
        server.active_standing_hooks_counter(),
        server.activity_notify(),
    );

    let bound = match server.bind() {
        Ok(bound) => bound,
        Err(err) => {
            host.shutdown_all(false).await;
            pooled_plugins.shutdown().await;
            return Err(err);
        }
    };

    if let Err(err) = pooled_plugins.start_global_plugins(&base_ws).await {
        tracing::error!(
            error = %format_args!("{err:#}"),
            "ox daemon failed to start global plugins"
        );
        bound
            .shutdown_with_cleanup(|| async {
                pooled_plugins.shutdown().await;
            })
            .await;
        return Err(err);
    }

    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_shutdown.cancel();
    });

    let drain_task = pooled_plugins.spawn_drain_task(shutdown.clone());

    bound
        .run_with_cleanup(|| async {
            shutdown.cancel();
            _ = drain_task.await;
            pooled_plugins.shutdown().await;
        })
        .await
}

struct DaemonSessionFactory {
    base_config_path: Option<PathBuf>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    trust_flag: bool,
    pooled_plugins: Arc<PooledWorkspacePlugins>,
}

#[async_trait]
impl SessionFactory for DaemonSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let ws_args = WorkspaceArgs {
            provider: ProviderArgs {
                config: self.base_config_path.clone(),
                ..ProviderArgs::default()
            },
            cwd: req.cwd.clone(),
            max_turns: None,
            trust: self.trust_flag,
            mode: None,
        };
        let ws = WorkspaceRuntime::resolve(
            &ws_args,
            resolve_default_config_path(),
            ResolveWorkspaceOptions {
                clear_reasoning_effort: true,
                force_untrusted: req.untrusted,
                ..ResolveWorkspaceOptions::default()
            },
        )
        .await?;
        let canonical_workdir = canonicalize_or_keep(&ws.workdir);

        let SessionPluginLease {
            plugins,
            host_callbacks,
            lease,
        } = self
            .pooled_plugins
            .acquire_session_plugins_for_workdir(&ws, &canonical_workdir, ws.trust)
            .await?;
        let options = AcpSessionOptions {
            session_store: self.session_store.as_ref(),
            session_db: self.session_db.as_deref(),
            explicit_config: self.base_config_path.as_deref(),
            explicit_system: None,
            cli_reasoning_effort: None,
            cli_mode: None,
            max_turns: None,
            trust_flag: self.trust_flag,
        };

        let peer_session_id = req.session_id.clone();
        let mut session =
            create_session_for_workspace(&ws, &plugins, options, req, host_callbacks).await?;
        session = attach_peer_registry_handle(session, peer_session_id, canonical_workdir);
        Ok(session.with_on_shutdown(move || async move {
            drop(lease);
        }))
    }
}

fn attach_peer_registry_handle(
    mut session: AcpSession,
    peer_session_id: String,
    canonical_workdir: PathBuf,
) -> AcpSession {
    let Some(peer_mailbox) = session.team().map(|team| Arc::clone(team.mailbox())) else {
        return session;
    };
    if let Some(peer_handle) =
        start_peer_session_handle(peer_mailbox, peer_session_id, canonical_workdir, None)
    {
        session = session.with_on_shutdown(move || async move {
            peer_handle.shutdown().await;
        });
    }
    session
}
