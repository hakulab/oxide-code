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
    parse_required_params,
};
use ox_core::plugin::PluginLifecycleEvent;
use ox_jsonrpc::unix::{bind_private_unix_listener, is_transient_accept_error, verify_peer_uid};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DAEMON_SHUTDOWN_METHOD, DAEMON_STATUS_METHOD, DaemonAttachMode, DaemonAttachParams,
    DaemonAttachResult, DaemonDetachParams, DaemonListSessionsParams, DaemonListSessionsResult,
    DaemonSessionInfo, DaemonShutdownParams, DaemonStatusResult,
};

/// Configuration for [`DaemonServer`].
pub struct DaemonServerConfig {
    /// Path to the Unix domain socket to bind.
    pub socket_path: PathBuf,
    /// Whether this daemon was transparently auto-started.
    pub auto_started: bool,
    /// Optional idle-shutdown timeout (used for auto-started daemons). When `Some`, the daemon
    /// exits after the timeout elapses with `attached_clients == 0 && live_sessions == 0 &&
    /// active_standing_hooks == 0`.
    pub idle_timeout: Option<Duration>,
    /// External cancellation token (for example, SIGINT or SIGTERM in `--foreground` mode).
    pub shutdown: CancellationToken,
    /// Optional receiver for plugin lifecycle events so restarted plugins refresh session commands.
    pub plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
}

/// Local Unix-socket session host daemon.
pub struct DaemonServer {
    config: DaemonServerConfig,
    host: Arc<SessionHost>,
    attached_clients: Arc<AtomicUsize>,
    active_standing_hooks: Arc<AtomicUsize>,
    activity_notify: Arc<Notify>,
    started_instant: Instant,
    started_at: Timestamp,
}

impl DaemonServer {
    /// Creates a new [`DaemonServer`] wrapping `host`.
    pub fn new(config: DaemonServerConfig, host: Arc<SessionHost>) -> Self {
        Self {
            config,
            host,
            attached_clients: Arc::new(AtomicUsize::new(0)),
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
    /// `attached_clients == 0 && live_sessions == 0 && active_standing_hooks == 0`.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.attached_clients.load(Ordering::Acquire) == 0
            && self.host.live_session_count() == 0
            && self.active_standing_hooks.load(Ordering::Acquire) == 0
    }

    /// Binds the private Unix domain socket and serves connections until `daemon/shutdown`,
    /// external shutdown signal, or auto-start idle timeout.
    pub async fn run(mut self) -> Result<()> {
        let (listener, _socket_guard) = bind_private_unix_listener(&self.config.socket_path)
            .with_context(|| {
                format!(
                    "failed to bind daemon Unix socket at {}",
                    self.config.socket_path.display()
                )
            })?;

        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let shutdown_force = Arc::new(AtomicBool::new(false));
        let extra_handler =
            self.build_extra_handler(Arc::clone(&shutdown_requested), Arc::clone(&shutdown_force));

        let session_closed = self.host.session_closed_notify();
        let mut plugin_lifecycle_rx = self.config.plugin_lifecycle_rx.take();
        let mut client_tasks = JoinSet::new();
        let mut idle_deadline: Option<TokioInstant> = None;
        let mut accept_err: Option<anyhow::Error> = None;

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
                () = self.config.shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    let stream = match accepted {
                        Ok((stream, _)) => stream,
                        Err(err) if is_transient_accept_error(&err) => {
                            tracing::warn!(error = %err, "transient daemon accept error");
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                        Err(err) => {
                            accept_err = Some(anyhow::Error::new(err).context("daemon accept failed"));
                            break;
                        }
                    };
                    if let Err(err) = verify_peer_uid(&stream) {
                        tracing::warn!(error = %err, "rejected daemon connection with mismatched peer UID");
                        continue;
                    }

                    idle_deadline = None;
                    self.spawn_client_connection(
                        &mut client_tasks,
                        stream,
                        Arc::clone(&extra_handler),
                        Arc::clone(&shutdown_requested),
                    );
                }
                () = async {
                    if let Some(sleep) = idle_sleep {
                        sleep.await;
                    }
                }, if idle_deadline.is_some() => {
                    if self.is_idle() {
                        tracing::info!("auto-started daemon idle timeout reached, shutting down");
                        break;
                    }
                    idle_deadline = None;
                }
                () = &mut activity_wait => {}
                () = &mut session_closed_wait => {}
                event = recv_plugin_lifecycle(&mut plugin_lifecycle_rx) => {
                    match event {
                        Some(PluginLifecycleEvent::Restarted { .. }) => {
                            self.host.refresh_all_commands();
                        }
                        Some(_) => {}
                        None => plugin_lifecycle_rx = None,
                    }
                }
            }
        }

        let force = shutdown_force.load(Ordering::Acquire);
        self.host.shutdown_all_with_force(force).await;
        client_tasks.shutdown().await;
        if let Some(err) = accept_err {
            return Err(err);
        }
        Ok(())
    }

    fn build_extra_handler(
        &self,
        shutdown_requested: Arc<AtomicBool>,
        shutdown_force: Arc<AtomicBool>,
    ) -> Arc<dyn ExtraMethodHandler> {
        Arc::new(DaemonExtraMethodHandler {
            socket_path: self.config.socket_path.display().to_string(),
            auto_started: self.config.auto_started,
            started_instant: self.started_instant,
            started_at: self.started_at,
            attached_clients: Arc::clone(&self.attached_clients),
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
        self.attached_clients.fetch_add(1, Ordering::AcqRel);
        let host = Arc::clone(&self.host);
        let clients = Arc::clone(&self.attached_clients);
        let notify = Arc::clone(&self.activity_notify);
        let conn_shutdown = self.config.shutdown.clone();
        client_tasks.spawn(async move {
            let _guard = ConnectedClientGuard { clients, notify };
            let (read_half, write_half) = stream.into_split();
            tokio::select! {
                biased;
                res = host.serve_connection(read_half, write_half, Some(handler), None) => {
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

async fn recv_plugin_lifecycle(
    rx: &mut Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
) -> Option<PluginLifecycleEvent> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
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
    socket_path: String,
    auto_started: bool,
    started_instant: Instant,
    started_at: Timestamp,
    attached_clients: Arc<AtomicUsize>,
    active_standing_hooks: Arc<AtomicUsize>,
    shutdown_requested: Arc<AtomicBool>,
    shutdown_force: Arc<AtomicBool>,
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
                socket_path: self.socket_path.clone(),
                started_at: self.started_at.to_string(),
                uptime_secs: self.started_instant.elapsed().as_secs(),
                auto_started: self.auto_started,
                attached_clients: self.attached_clients.load(Ordering::Acquire),
                live_sessions: ctx.host.live_session_count(),
                active_standing_hooks: self.active_standing_hooks.load(Ordering::Acquire),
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
        let parsed: DaemonListSessionsParams = match ox_jsonrpc::parse_optional_params(
            DAEMON_LIST_SESSIONS_METHOD,
            params.unwrap_or(Value::Null),
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                _ = ctx.writer.send_error(id, err).await?;
                return Ok(ExtraMethodOutcome::Handled);
            }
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
        let parsed: DaemonShutdownParams = match ox_jsonrpc::parse_optional_params(
            DAEMON_SHUTDOWN_METHOD,
            params.unwrap_or(Value::Null),
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                _ = ctx.writer.send_error(id, err).await?;
                return Ok(ExtraMethodOutcome::Handled);
            }
        };
        if parsed.force {
            self.shutdown_force.store(true, Ordering::Release);
        }
        self.shutdown_requested.store(true, Ordering::Release);
        if let Some(id) = id {
            _ = ctx.writer.send_result(id, json!({ "ok": true })).await;
        }
        Ok(ExtraMethodOutcome::CloseConnection(None))
    }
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
