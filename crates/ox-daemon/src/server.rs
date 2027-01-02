//! Multi-client Unix domain socket server hosting [`SessionHost`] and the `daemon/*` RPC
//! extension methods.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use jiff::Timestamp;
use ox_acp::{
    AttachMode, ConnectionContext, ExtraMethodHandler, ExtraMethodOutcome, ReplayMode, SessionHost,
    parse_optional_params, parse_required_params,
};
use ox_sys::socket::{SocketGuard, accept_verified, bind_private_unix_listener};
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DAEMON_SHUTDOWN_METHOD, DAEMON_STATUS_METHOD, DaemonAttachMode, DaemonAttachParams,
    DaemonAttachResult, DaemonDetachParams, DaemonListSessionsParams, DaemonListSessionsResult,
    DaemonSessionInfo, DaemonShutdownParams, DaemonShutdownResult, DaemonStatusResult,
};

/// Configuration for [`DaemonServer`].
pub struct DaemonServerConfig {
    /// Path to the Unix domain socket to bind.
    pub socket_path: PathBuf,
    /// Effective configuration file path loaded by the daemon, if any.
    pub config_path: Option<PathBuf>,
    /// Whether this daemon was transparently auto-started.
    pub auto_started: bool,
    /// Optional idle-shutdown timeout (used for auto-started daemons). When `Some`, the daemon
    /// exits after the timeout elapses with `connected_clients == 0 && live_sessions == 0 &&
    /// active_standing_hooks == 0`.
    pub idle_timeout: Option<Duration>,
    /// External cancellation token (for example, SIGINT or SIGTERM in `--foreground` mode).
    pub shutdown: CancellationToken,
}

/// Local Unix-socket session host daemon.
pub struct DaemonServer {
    config: DaemonServerConfig,
    host: Arc<SessionHost>,
    exe_path: Option<String>,
    connected_clients: Arc<AtomicUsize>,
    active_standing_hooks: Arc<AtomicUsize>,
    activity_notify: Arc<Notify>,
    started_instant: Instant,
    started_at: Timestamp,
}

/// A [`DaemonServer`] that has already acquired its private Unix listener and companion `.lock`
/// file and is ready to serve connections.
pub struct BoundDaemonServer {
    server: DaemonServer,
    listener: UnixListener,
    socket_guard: SocketGuard,
}

impl DaemonServer {
    /// Creates a new [`DaemonServer`] wrapping `host`.
    pub fn new(config: DaemonServerConfig, host: Arc<SessionHost>) -> Self {
        Self {
            config,
            host,
            exe_path: ox_sys::fs::current_exe_canonical()
                .and_then(|path| path.into_os_string().into_string().ok()),
            connected_clients: Arc::new(AtomicUsize::new(0)),
            active_standing_hooks: Arc::new(AtomicUsize::new(0)),
            activity_notify: Arc::new(Notify::new()),
            started_instant: Instant::now(),
            started_at: Timestamp::now(),
        }
    }

    /// Returns a handle to the active standing-hooks counter used by the idle-shutdown predicate.
    #[doc(hidden)]
    pub fn active_standing_hooks_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active_standing_hooks)
    }

    /// Returns the activity [`Notify`] that wakes the idle-shutdown monitor when external liveness
    /// counters change.
    #[doc(hidden)]
    pub fn activity_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.activity_notify)
    }

    /// Evaluates the daemon idle-shutdown predicate:
    /// `connected_clients == 0 && live_sessions == 0 && active_standing_hooks == 0`.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.connected_clients.load(Ordering::Acquire) == 0
            && self.host.live_session_count() == 0
            && self.active_standing_hooks.load(Ordering::Acquire) == 0
    }

    /// Acquires the private Unix domain socket and companion `.lock` file before starting
    /// long-lived daemon resources or serving connections.
    pub fn bind(self) -> Result<BoundDaemonServer> {
        let (listener, socket_guard) = match bind_private_unix_listener(&self.config.socket_path)
            .with_context(|| {
                format!(
                    "failed to bind daemon Unix socket at {}",
                    self.config.socket_path.display()
                )
            }) {
            Ok(bound) => bound,
            Err(err) => {
                tracing::error!(
                    socket = %self.config.socket_path.display(),
                    error = %format_args!("{err:#}"),
                    "ox daemon failed to bind socket"
                );
                return Err(err);
            }
        };
        Ok(BoundDaemonServer {
            server: self,
            listener,
            socket_guard,
        })
    }

    /// Binds the private Unix domain socket and serves connections until `daemon/shutdown`,
    /// external shutdown signal, or auto-start idle timeout.
    pub async fn run(self) -> Result<()> {
        self.run_with_cleanup(|| async {}).await
    }

    /// Binds the private Unix domain socket, serves connections until shutdown, then drops the
    /// listener and unlinks the socket path before running `on_shutdown` while keeping the
    /// companion `.lock` file reserved until `on_shutdown` completes.
    ///
    /// Also awaits `on_shutdown` if binding the Unix socket fails so caller-owned resources shut
    /// down cleanly.
    pub async fn run_with_cleanup<F, Fut>(self, on_shutdown: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        match self.bind() {
            Ok(bound) => bound.run_with_cleanup(on_shutdown).await,
            Err(err) => {
                on_shutdown().await;
                Err(err)
            }
        }
    }

    async fn serve_until_shutdown(
        &self,
        listener: &tokio::net::UnixListener,
        client_tasks: &mut JoinSet<()>,
        shutdown_requested: &Arc<AtomicBool>,
        shutdown_force: &Arc<AtomicBool>,
        extra_handler: &Arc<dyn ExtraMethodHandler>,
    ) -> (&'static str, Option<anyhow::Error>) {
        let session_closed = self.host.session_closed_notify();
        let mut idle_deadline: Option<TokioInstant> = None;

        loop {
            while client_tasks.try_join_next().is_some() {}

            // Register wake-up waiters BEFORE inspecting `is_idle()` to prevent lost notifications.
            let activity_wait = self.activity_notify.notified();
            tokio::pin!(activity_wait);
            activity_wait.as_mut().enable();

            let session_closed_wait = session_closed.notified();
            tokio::pin!(session_closed_wait);
            session_closed_wait.as_mut().enable();

            let idle_now = self.is_idle();
            if self.config.auto_started
                && let Some(timeout) = self.config.idle_timeout
                && idle_now
            {
                idle_deadline.get_or_insert_with(|| TokioInstant::now() + timeout);
            } else {
                idle_deadline = None;
            }

            let idle_sleep = idle_deadline.map(tokio::time::sleep_until);

            tokio::select! {
                biased;
                () = self.config.shutdown.cancelled() => {
                    let reason = if shutdown_requested.load(Ordering::Acquire) {
                        if shutdown_force.load(Ordering::Acquire) {
                            "rpc_force"
                        } else {
                            "rpc"
                        }
                    } else {
                        "signal"
                    };
                    return (reason, None);
                }
                accepted = accept_verified(listener, idle_deadline) => {
                    let stream = match accepted {
                        Ok(stream) => stream,
                        Err(err) => {
                            let err = anyhow::Error::new(err).context("daemon accept failed");
                            tracing::error!(
                                socket = %self.config.socket_path.display(),
                                error = %format_args!("{err:#}"),
                                "ox daemon accept loop failed"
                            );
                            return ("accept_error", Some(err));
                        }
                    };

                    idle_deadline = None;
                    self.spawn_client_connection(
                        client_tasks,
                        stream,
                        Arc::clone(extra_handler),
                        Arc::clone(shutdown_requested),
                    );
                }
                () = async {
                    if let Some(sleep) = idle_sleep {
                        sleep.await;
                    }
                }, if idle_deadline.is_some() => {
                    if self.is_idle() {
                        return ("idle_timeout", None);
                    }
                    idle_deadline = None;
                }
                () = &mut activity_wait => {}
                () = &mut session_closed_wait => {}
            }
        }
    }

    fn build_extra_handler(
        &self,
        shutdown_requested: Arc<AtomicBool>,
        shutdown_force: Arc<AtomicBool>,
    ) -> Arc<dyn ExtraMethodHandler> {
        Arc::new(DaemonExtraMethodHandler {
            exe_path: self.exe_path.clone(),
            socket_path: self.config.socket_path.display().to_string(),
            config_path: self
                .config
                .config_path
                .as_ref()
                .map(|p| p.display().to_string()),
            auto_started: self.config.auto_started,
            started_instant: self.started_instant,
            started_at: self.started_at,
            active_standing_hooks: Arc::clone(&self.active_standing_hooks),
            shutdown_requested,
            shutdown_force,
        })
    }

    fn spawn_client_connection(
        &self,
        client_tasks: &mut JoinSet<()>,
        stream: tokio::net::UnixStream,
        handler: Arc<dyn ExtraMethodHandler>,
        shutdown_requested: Arc<AtomicBool>,
    ) {
        self.connected_clients.fetch_add(1, Ordering::AcqRel);
        let host = Arc::clone(&self.host);
        let clients = Arc::clone(&self.connected_clients);
        let notify = Arc::clone(&self.activity_notify);
        let conn_shutdown = self.config.shutdown.clone();
        client_tasks.spawn(async move {
            let _guard = ConnectedClientGuard { clients, notify };
            let (read_half, write_half) = stream.into_split();
            tokio::select! {
                biased;
                res = host.serve_connection(read_half, write_half, Some(handler)) => {
                    if let Err(err) = res {
                        tracing::debug!(error = %format_args!("{err:#}"), "daemon client connection ended with error");
                    }
                    if shutdown_requested.load(Ordering::Acquire) {
                        conn_shutdown.cancel();
                    }
                }
                () = conn_shutdown.cancelled() => {}
            }
        });
    }
}

impl BoundDaemonServer {
    /// Serves connections until `daemon/shutdown`, external shutdown signal, or auto-start idle
    /// timeout, then drops the listener and unlinks the socket path before running `on_shutdown`
    /// while keeping the companion `.lock` file reserved until `on_shutdown` completes.
    pub async fn run_with_cleanup<F, Fut>(self, on_shutdown: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Self {
            server,
            listener,
            mut socket_guard,
        } = self;

        tracing::info!(
            pid = std::process::id(),
            version = env!("CARGO_PKG_VERSION"),
            socket = %server.config.socket_path.display(),
            auto_started = server.config.auto_started,
            "ox daemon started"
        );

        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let shutdown_force = Arc::new(AtomicBool::new(false));
        let extra_handler = server
            .build_extra_handler(Arc::clone(&shutdown_requested), Arc::clone(&shutdown_force));
        let mut client_tasks = JoinSet::new();

        let (shutdown_reason, accept_err) = server
            .serve_until_shutdown(
                &listener,
                &mut client_tasks,
                &shutdown_requested,
                &shutdown_force,
                &extra_handler,
            )
            .await;

        drop(listener);
        socket_guard.unlink_socket();
        let force = shutdown_force.load(Ordering::Acquire);
        tracing::info!(
            pid = std::process::id(),
            socket = %server.config.socket_path.display(),
            reason = shutdown_reason,
            force,
            uptime_secs = server.started_instant.elapsed().as_secs(),
            "ox daemon shutting down"
        );
        server.host.shutdown_all_with_force(force).await;
        client_tasks.shutdown().await;
        on_shutdown().await;
        drop(socket_guard);
        tracing::info!(
            pid = std::process::id(),
            socket = %server.config.socket_path.display(),
            reason = shutdown_reason,
            "ox daemon stopped"
        );
        accept_err.map_or(Ok(()), Err)
    }

    /// Aborts startup after binding, unlinking the socket and shutting down the host before
    /// awaiting `on_shutdown` while keeping the companion `.lock` file reserved until cleanup
    /// completes.
    pub async fn shutdown_with_cleanup<F, Fut>(self, on_shutdown: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Self {
            server,
            listener,
            mut socket_guard,
        } = self;

        drop(listener);
        socket_guard.unlink_socket();
        server.host.shutdown_all().await;
        on_shutdown().await;
        drop(socket_guard);
    }
}

struct ConnectedClientGuard {
    clients: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for ConnectedClientGuard {
    fn drop(&mut self) {
        if self.clients.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.notify.notify_waiters();
        }
    }
}

struct DaemonExtraMethodHandler {
    exe_path: Option<String>,
    socket_path: String,
    config_path: Option<String>,
    auto_started: bool,
    started_instant: Instant,
    started_at: Timestamp,
    active_standing_hooks: Arc<AtomicUsize>,
    shutdown_requested: Arc<AtomicBool>,
    shutdown_force: Arc<AtomicBool>,
}

#[async_trait]
impl ExtraMethodHandler for DaemonExtraMethodHandler {
    async fn handle_method(
        &self,
        ctx: &ConnectionContext<'_>,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        match method {
            DAEMON_STATUS_METHOD => self.handle_status(ctx, id).await,
            DAEMON_LIST_SESSIONS_METHOD => self.handle_list_sessions(ctx, id, params).await,
            DAEMON_ATTACH_METHOD => self.handle_attach(ctx, id, params).await,
            DAEMON_DETACH_METHOD => self.handle_detach(ctx, id, params).await,
            DAEMON_SHUTDOWN_METHOD => self.handle_shutdown(ctx, id, params).await,
            _ => Ok(ExtraMethodOutcome::NotFound),
        }
    }
}

impl DaemonExtraMethodHandler {
    async fn handle_status(
        &self,
        ctx: &ConnectionContext<'_>,
        id: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        if let Some(id) = id {
            let result = DaemonStatusResult {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                exe_path: self.exe_path.clone(),
                socket_path: self.socket_path.clone(),
                started_at: self.started_at.to_string(),
                uptime_secs: self.started_instant.elapsed().as_secs(),
                auto_started: self.auto_started,
                attached_clients: ctx.host.attached_client_count(),
                live_sessions: ctx.host.live_session_count(),
                active_standing_hooks: self.active_standing_hooks.load(Ordering::Acquire),
                config_path: self.config_path.clone(),
            };
            _ = ctx
                .writer
                .send_result(id, serde_json::to_value(result)?)
                .await?;
        }
        Ok(ExtraMethodOutcome::Handled)
    }

    async fn handle_list_sessions(
        &self,
        ctx: &ConnectionContext<'_>,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        let Some(parsed) = parse_optional_params::<DaemonListSessionsParams>(
            ctx.writer,
            DAEMON_LIST_SESSIONS_METHOD,
            id.as_ref(),
            params,
        )
        .await?
        else {
            return Ok(ExtraMethodOutcome::Handled);
        };
        if let Some(id) = id {
            let live = ctx.host.list_live_sessions(parsed.cwd.as_deref());
            let sessions = live
                .into_iter()
                .map(|s| DaemonSessionInfo {
                    session_id: s.session_id,
                    cwd: s.cwd,
                    title: s.title,
                    model: s.model,
                    mode: s.mode,
                    state: s.state.as_str().to_owned(),
                    attached_clients: s.attached_clients,
                    latest_seq: s.latest_seq,
                    created_at: Timestamp::from_millisecond(s.created_at_ms)
                        .ok()
                        .map(|ts| ts.to_string()),
                    updated_at: Timestamp::from_millisecond(s.updated_at_ms)
                        .ok()
                        .map(|ts| ts.to_string()),
                })
                .collect();
            let result = DaemonListSessionsResult { sessions };
            _ = ctx
                .writer
                .send_result(id, serde_json::to_value(result)?)
                .await?;
        }
        Ok(ExtraMethodOutcome::Handled)
    }

    async fn handle_attach(
        &self,
        ctx: &ConnectionContext<'_>,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        let Some(parsed) =
            parse_required_params::<DaemonAttachParams>(ctx.writer, id.as_ref(), params).await?
        else {
            return Ok(ExtraMethodOutcome::Handled);
        };
        let acp_mode = match parsed.mode {
            DaemonAttachMode::Interactive => AttachMode::Interactive,
            DaemonAttachMode::Observer => AttachMode::Observer,
        };
        let replay_mode = match parsed.after_seq {
            Some(seq) => ReplayMode::AfterSeq(seq),
            None => ReplayMode::Snapshot,
        };
        match ctx
            .attach_session(&parsed.session_id, acp_mode, replay_mode)
            .await
        {
            Ok(outcome) => {
                if let Some(id) = id {
                    let result = DaemonAttachResult {
                        session_id: outcome.session_id,
                        mode: parsed.mode,
                        state: outcome.state.as_str().to_owned(),
                        latest_seq: outcome.latest_seq,
                        replayed_from: outcome.replayed_from.to_owned(),
                        modes: outcome.modes,
                        config_options: outcome.config_options,
                    };
                    _ = ctx
                        .writer
                        .send_result(id, serde_json::to_value(result)?)
                        .await?;
                }
            }
            Err(err) => {
                _ = ctx.writer.send_error(id, err).await?;
            }
        }
        Ok(ExtraMethodOutcome::Handled)
    }

    async fn handle_detach(
        &self,
        ctx: &ConnectionContext<'_>,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        let Some(parsed) =
            parse_required_params::<DaemonDetachParams>(ctx.writer, id.as_ref(), params).await?
        else {
            return Ok(ExtraMethodOutcome::Handled);
        };
        match ctx.detach_session(&parsed.session_id) {
            Ok(()) => {
                if let Some(id) = id {
                    _ = ctx.writer.send_result(id, json!({})).await?;
                }
            }
            Err(err) => {
                _ = ctx.writer.send_error(id, err).await?;
            }
        }
        Ok(ExtraMethodOutcome::Handled)
    }

    async fn handle_shutdown(
        &self,
        ctx: &ConnectionContext<'_>,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        let Some(parsed) = parse_optional_params::<DaemonShutdownParams>(
            ctx.writer,
            DAEMON_SHUTDOWN_METHOD,
            id.as_ref(),
            params,
        )
        .await?
        else {
            return Ok(ExtraMethodOutcome::Handled);
        };
        if parsed.only_if_idle {
            let live_sessions = ctx.host.live_session_count();
            if live_sessions > 0 {
                if let Some(id) = id {
                    let result = DaemonShutdownResult {
                        ok: false,
                        live_sessions,
                    };
                    _ = ctx
                        .writer
                        .send_result(id, serde_json::to_value(result)?)
                        .await;
                }
                return Ok(ExtraMethodOutcome::Handled);
            }
        }
        if parsed.force {
            self.shutdown_force.store(true, Ordering::Release);
        }
        self.shutdown_requested.store(true, Ordering::Release);
        if let Some(id) = id {
            let result = DaemonShutdownResult {
                ok: true,
                live_sessions: 0,
            };
            _ = ctx
                .writer
                .send_result(id, serde_json::to_value(result)?)
                .await;
        }
        Ok(ExtraMethodOutcome::CloseConnection(None))
    }
}
