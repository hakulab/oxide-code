//! Plugin process initialization, crash recovery, reload, and lifecycle events.

use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use ox_sys::sync::lock_unpoisoned;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::transport::{AbortOnDrop, PluginTransport, RpcCall};
use super::{
    DEFAULT_PLUGIN_TIMEOUT_MS, HostCapabilities, InitializeParams, NegotiatedProtocol,
    PROTOCOL_VERSION, PluginClient, PluginError, PluginInitOptions, PluginManifest,
    SUPPORTED_PROTOCOL_VERSIONS, SpawnSource, negotiate_protocol,
};
use crate::retry::{BackoffPolicy, DEFAULT_RETRY_ATTEMPTS};

/// Maximum consecutive automatic restart attempts after a plugin process crashes.
pub const MAX_PLUGIN_RESTART_ATTEMPTS: usize = DEFAULT_RETRY_ATTEMPTS;

const PLUGIN_RESTART_BACKOFF: BackoffPolicy =
    BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(16));

/// Default exponential backoff delays between consecutive automatic plugin restart attempts.
pub const DEFAULT_RESTART_BACKOFFS: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS] =
    PLUGIN_RESTART_BACKOFF.schedule();

/// Duration a plugin must remain healthy before its consecutive restart failure counter resets.
pub const HEALTHY_RESTART_RESET_DURATION: Duration = Duration::from_secs(60);

/// Lifecycle event emitted when a plugin restarts or transitions to unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLifecycleEvent {
    /// Automatic restart attempt `attempt` of `max_attempts` has started for `plugin`.
    Restarting {
        /// Plugin manifest name.
        plugin: String,
        /// One-based restart attempt number.
        attempt: usize,
        /// Maximum restart attempts before marking the plugin unavailable.
        max_attempts: usize,
    },
    /// `plugin` restarted successfully and is healthy again.
    Restarted {
        /// Plugin manifest name.
        plugin: String,
    },
    /// An in-progress automatic restart for `plugin` was cancelled or aborted before completing.
    RestartCancelled {
        /// Plugin manifest name.
        plugin: String,
    },
    /// `plugin` exhausted automatic restart attempts or failed manual reload and is unavailable.
    Unavailable {
        /// Plugin manifest name.
        plugin: String,
        /// Last failure reason.
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CrashReplay<'a> {
    Allow,
    AllowIfReadOnlyTool(&'a str),
    Forbid,
    ForbidTool(&'a str),
}

impl CrashReplay<'_> {
    pub(super) const fn allows_replay(self) -> bool {
        matches!(self, Self::Allow | Self::AllowIfReadOnlyTool(_))
    }
}

#[derive(Debug, Clone)]
pub(super) enum HealthState {
    Healthy,
    Unavailable { attempts: usize, last_error: String },
    ShutDown,
}

enum RestartPrep {
    AlreadyRestarted(Arc<PluginTransport>),
    NeedsRestart {
        old_transport: Arc<PluginTransport>,
        start_idx: usize,
    },
}

struct RestartLifecycleGuard<'a> {
    client: &'a PluginClient,
    active: bool,
}

impl<'a> RestartLifecycleGuard<'a> {
    const fn new(client: &'a PluginClient) -> Self {
        Self {
            client,
            active: false,
        }
    }

    const fn arm(&mut self) {
        self.active = true;
    }

    const fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for RestartLifecycleGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.client
                .emit_lifecycle(PluginLifecycleEvent::RestartCancelled {
                    plugin: self.client.name(),
                });
        }
    }
}

impl PluginClient {
    /// Attaches an observer channel receiving [`PluginLifecycleEvent`] notifications on restart
    /// attempts, recovery, and unavailability.
    #[must_use]
    pub fn with_lifecycle_sender(
        mut self,
        tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
    ) -> Self {
        self.lifecycle_tx = Some(tx);
        self
    }

    /// Returns `true` if the plugin has been marked unavailable after repeated restart failures.
    pub fn is_unavailable(&self) -> bool {
        matches!(
            lock_unpoisoned(&self.state).health,
            HealthState::Unavailable { .. }
        )
    }

    /// Returns the last restart failure reason if this plugin is currently marked unavailable.
    pub fn unavailable_reason(&self) -> Option<String> {
        match &lock_unpoisoned(&self.state).health {
            HealthState::Unavailable { last_error, .. } => Some(last_error.clone()),
            HealthState::Healthy | HealthState::ShutDown => None,
        }
    }

    /// Immediately restarts a subprocess-backed plugin without waiting for backoff delays,
    /// clearing any unavailable state on success.
    pub async fn reload(&self) -> Result<(), PluginError> {
        let Some(source) = &self.spawn_source else {
            return Err(PluginError::Protocol(
                "cannot reload stream-backed plugin without a spawn command".into(),
            ));
        };

        let _restart_guard = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(PluginError::Closed),
            guard = self.restart_lock.lock() => guard,
        };
        let old_transport = {
            let state = lock_unpoisoned(&self.state);
            if matches!(state.health, HealthState::ShutDown) {
                return Err(PluginError::Closed);
            }
            Arc::clone(&state.transport)
        };
        _ = old_transport.shutdown_child().await;

        match self.spawn_and_init(source, Some(&self.shutdown)).await {
            Ok((new_transport, new_manifest, new_negotiated)) => {
                let (_, plugin_name) = self
                    .install_restarted_state(new_transport, new_manifest, new_negotiated, 0)
                    .await?;
                self.emit_lifecycle(PluginLifecycleEvent::Restarted {
                    plugin: plugin_name,
                });
                Ok(())
            }

            Err(err) => {
                let attempts = match &lock_unpoisoned(&self.state).health {
                    HealthState::Unavailable { attempts, .. } => *attempts,
                    HealthState::Healthy | HealthState::ShutDown => 1,
                };
                _ = self.mark_unavailable(attempts, err.to_string());
                Err(err)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_unavailable_for_test(&self, reason: impl Into<String>) {
        lock_unpoisoned(&self.state).health = HealthState::Unavailable {
            attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            last_error: reason.into(),
        };
    }

    pub(super) async fn ensure_restarted(
        &self,
        failed_generation: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Arc<PluginTransport>, PluginError> {
        let _restart_guard = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(PluginError::Closed),
            () = crate::cancelled_or_pending(cancel) => return Err(PluginError::Cancelled),
            guard = self.restart_lock.lock() => guard,
        };

        let (old_transport, start_idx) = match self.prepare_restart(failed_generation)? {
            RestartPrep::AlreadyRestarted(transport) => return Ok(transport),
            RestartPrep::NeedsRestart {
                old_transport,
                start_idx,
            } => (old_transport, start_idx),
        };

        let Some(source) = &self.spawn_source else {
            return Err(PluginError::Closed);
        };

        let exit_status = old_transport.shutdown_child().await;
        log_unexpected_plugin_exit(&self.name(), exit_status, &old_transport);

        let mut last_error = String::new();
        let max_attempts = self.restart_backoffs.len();
        let mut lifecycle_guard = RestartLifecycleGuard::new(self);
        for (idx, delay) in self
            .restart_backoffs
            .iter()
            .copied()
            .enumerate()
            .skip(start_idx)
        {
            if self.shutdown.is_cancelled() {
                return Err(PluginError::Closed);
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(PluginError::Cancelled);
            }

            let attempt = idx + 1;
            let plugin_name = self.name();
            self.emit_lifecycle(PluginLifecycleEvent::Restarting {
                plugin: plugin_name.clone(),
                attempt,
                max_attempts,
            });
            lifecycle_guard.arm();
            tracing::warn!(
                plugin = %plugin_name,
                attempt,
                max_attempts,
                delay_ms = delay.as_millis(),
                "restarting crashed plugin"
            );

            self.wait_restart_backoff(delay, cancel).await?;

            match self.spawn_and_init_cancellable(source, cancel).await {
                Ok((new_transport, new_manifest, new_negotiated)) => {
                    return self
                        .finish_restart_success(
                            new_transport,
                            new_manifest,
                            new_negotiated,
                            attempt,
                            &mut lifecycle_guard,
                        )
                        .await;
                }
                Err(PluginError::Closed) if self.shutdown.is_cancelled() => {
                    return Err(PluginError::Closed);
                }
                Err(PluginError::Cancelled) => {
                    return Err(PluginError::Cancelled);
                }
                Err(err) => {
                    tracing::warn!(
                        plugin = %plugin_name,
                        attempt,
                        max_attempts,
                        error = %err,
                        "plugin restart attempt failed"
                    );
                    last_error = err.to_string();
                }
            }
        }

        if last_error.is_empty() {
            last_error.push_str("plugin crashed repeatedly within healthy cooldown");
        }
        if self.mark_unavailable(max_attempts, last_error.clone()) {
            lifecycle_guard.disarm();
        }

        Err(PluginError::Unavailable {
            plugin: self.name(),
            attempts: max_attempts,
            last_error,
        })
    }

    fn prepare_restart(&self, failed_generation: u64) -> Result<RestartPrep, PluginError> {
        let mut state = lock_unpoisoned(&self.state);
        match &state.health {
            HealthState::ShutDown => Err(PluginError::Closed),
            HealthState::Unavailable {
                attempts,
                last_error,
            } => Err(PluginError::Unavailable {
                plugin: state.manifest.name.clone(),
                attempts: *attempts,
                last_error: last_error.clone(),
            }),
            HealthState::Healthy => {
                if state.generation != failed_generation && !state.transport.is_closed() {
                    return Ok(RestartPrep::AlreadyRestarted(Arc::clone(&state.transport)));
                }
                let now = tokio::time::Instant::now();
                if now.saturating_duration_since(state.healthy_since)
                    > HEALTHY_RESTART_RESET_DURATION
                {
                    state.consecutive_restart_failures = 0;
                }
                Ok(RestartPrep::NeedsRestart {
                    old_transport: Arc::clone(&state.transport),
                    start_idx: state.consecutive_restart_failures,
                })
            }
        }
    }

    pub(super) fn validate_post_restart(&self, replay: CrashReplay<'_>) -> Result<(), PluginError> {
        match replay {
            CrashReplay::Allow | CrashReplay::Forbid => Ok(()),
            CrashReplay::AllowIfReadOnlyTool(name) => {
                if !self.has_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` was removed after restart"
                    )));
                }
                if !self.is_read_only_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` is no longer read-only after restart"
                    )));
                }
                Ok(())
            }
            CrashReplay::ForbidTool(name) => {
                if !self.has_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` was removed after restart"
                    )));
                }
                Ok(())
            }
        }
    }

    async fn wait_restart_backoff(
        &self,
        delay: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), PluginError> {
        if !delay.is_zero() {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => Err(PluginError::Closed),
                () = crate::cancelled_or_pending(cancel) => Err(PluginError::Cancelled),
                () = tokio::time::sleep(delay) => Ok(()),
            }
        } else if self.shutdown.is_cancelled() {
            Err(PluginError::Closed)
        } else if cancel.is_some_and(CancellationToken::is_cancelled) {
            Err(PluginError::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn spawn_and_init_cancellable(
        &self,
        source: &SpawnSource,
        cancel: Option<&CancellationToken>,
    ) -> Result<(PluginTransport, PluginManifest, NegotiatedProtocol), PluginError> {
        let attempt_cancel = self.shutdown.child_token();
        let _forward_guard = cancel.map(|caller| {
            let caller = caller.clone();
            let target = attempt_cancel.clone();
            AbortOnDrop(tokio::spawn(async move {
                caller.cancelled().await;
                target.cancel();
            }))
        });
        self.spawn_and_init(source, Some(&attempt_cancel)).await
    }

    async fn spawn_and_init(
        &self,
        source: &SpawnSource,
        cancel: Option<&CancellationToken>,
    ) -> Result<(PluginTransport, PluginManifest, NegotiatedProtocol), PluginError> {
        let transport = PluginTransport::spawn(
            &source.config,
            source.workdir.as_deref(),
            Arc::clone(&source.callback),
        )?;
        let options = PluginInitOptions {
            plugin_config: source.config.config.clone(),
            timeout: self.timeout,
            startup_timeout: source.config.startup_timeout(),
        };
        match initialize_transport(&transport, &options, cancel).await {
            Ok((manifest, negotiated)) => Ok((transport, manifest, negotiated)),
            Err(PluginError::Cancelled) if self.shutdown.is_cancelled() => Err(PluginError::Closed),
            Err(err) => Err(err),
        }
    }

    async fn finish_restart_success(
        &self,
        new_transport: PluginTransport,
        new_manifest: PluginManifest,
        new_negotiated: NegotiatedProtocol,
        attempt: usize,
        lifecycle_guard: &mut RestartLifecycleGuard<'_>,
    ) -> Result<Arc<PluginTransport>, PluginError> {
        let (installed, updated_name) = self
            .install_restarted_state(new_transport, new_manifest, new_negotiated, attempt)
            .await?;
        lifecycle_guard.disarm();
        self.emit_lifecycle(PluginLifecycleEvent::Restarted {
            plugin: updated_name.clone(),
        });
        tracing::info!(
            plugin = %updated_name,
            attempt,
            "plugin restarted successfully"
        );
        Ok(installed)
    }

    async fn install_restarted_state(
        &self,
        new_transport: PluginTransport,
        new_manifest: PluginManifest,
        new_negotiated: NegotiatedProtocol,
        consecutive_restart_failures: usize,
    ) -> Result<(Arc<PluginTransport>, String), PluginError> {
        let new_transport = Arc::new(new_transport);
        let plugin_name = new_manifest.name.clone();
        let shut_down = {
            let mut state = lock_unpoisoned(&self.state);
            if matches!(state.health, HealthState::ShutDown) {
                true
            } else {
                state.generation += 1;
                state.transport = Arc::clone(&new_transport);
                state.health = HealthState::Healthy;
                state.healthy_since = tokio::time::Instant::now();
                state.consecutive_restart_failures = consecutive_restart_failures;
                state.manifest = Arc::new(new_manifest);
                state.negotiated = new_negotiated;
                false
            }
        };
        if shut_down {
            _ = new_transport.shutdown_child().await;
            return Err(PluginError::Closed);
        }
        Ok((new_transport, plugin_name))
    }

    fn mark_unavailable(&self, attempts: usize, reason: String) -> bool {
        let plugin_name = {
            let mut state = lock_unpoisoned(&self.state);
            if matches!(state.health, HealthState::ShutDown) {
                None
            } else {
                state.health = HealthState::Unavailable {
                    attempts,
                    last_error: reason.clone(),
                };
                Some(state.manifest.name.clone())
            }
        };
        if let Some(plugin) = plugin_name {
            self.emit_lifecycle(PluginLifecycleEvent::Unavailable { plugin, reason });
            true
        } else {
            false
        }
    }

    fn emit_lifecycle(&self, event: PluginLifecycleEvent) {
        if let Some(tx) = &self.lifecycle_tx {
            _ = tx.send(event);
        }
    }
}

pub(super) async fn initialize_transport(
    transport: &PluginTransport,
    options: &PluginInitOptions,
    cancel: Option<&CancellationToken>,
) -> Result<(PluginManifest, NegotiatedProtocol), PluginError> {
    match handshake_transport(transport, options, cancel).await {
        Ok(result) => Ok(result),
        Err(err) => {
            let exit_status = transport.shutdown_child().await;
            log_plugin_init_failure(transport, exit_status, &err);
            Err(err)
        }
    }
}

async fn handshake_transport(
    transport: &PluginTransport,
    options: &PluginInitOptions,
    cancel: Option<&CancellationToken>,
) -> Result<(PluginManifest, NegotiatedProtocol), PluginError> {
    let plugin_config = if options.plugin_config.is_null() {
        json!({})
    } else {
        options.plugin_config.clone()
    };

    let init_params = serde_json::to_value(InitializeParams {
        protocol_version: PROTOCOL_VERSION,
        supported_protocol_versions: SUPPORTED_PROTOCOL_VERSIONS.to_vec(),
        capabilities: HostCapabilities::v1_default(),
        config: plugin_config,
    })?;

    let init_result = transport
        .send_request(RpcCall {
            id: 1,
            method: "initialize",
            params: init_params,
            timeout: options.startup_timeout,
            cancel,
            detach: None,
        })
        .await?;
    let manifest: PluginManifest = serde_json::from_value(init_result)?;
    let negotiated = negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, &manifest)?;
    Ok((manifest, negotiated))
}

fn log_plugin_init_failure(
    transport: &PluginTransport,
    exit_status: Option<ExitStatus>,
    err: &PluginError,
) {
    if matches!(err, PluginError::Cancelled) {
        return;
    }
    let Some(plugin) = transport.plugin_name() else {
        return;
    };
    let stderr_tail = transport.stderr_tail();
    tracing::error!(
        plugin = %plugin,
        exit_status = exit_status.map(tracing::field::display),
        error = %err,
        stderr_tail = stderr_tail.as_deref(),
        "plugin failed to initialize"
    );
}

fn log_unexpected_plugin_exit(
    plugin: &str,
    exit_status: Option<ExitStatus>,
    transport: &PluginTransport,
) {
    let stderr_tail = transport.stderr_tail();
    if stderr_tail.is_none() && exit_status.is_none_or(|status| status.success()) {
        return;
    }
    tracing::warn!(
        plugin = %plugin,
        exit_status = exit_status.map(tracing::field::display),
        stderr_tail = stderr_tail.as_deref(),
        "plugin process exited unexpectedly"
    );
}

pub(super) fn log_nonzero_shutdown_exit(
    plugin: &str,
    exit_status: Option<ExitStatus>,
    transport: &PluginTransport,
) {
    let Some(status) = exit_status else {
        return;
    };
    if status.success() {
        return;
    }
    let stderr_tail = transport.stderr_tail();
    tracing::warn!(
        plugin = %plugin,
        exit_status = %status,
        stderr_tail = stderr_tail.as_deref(),
        "plugin exited with non-zero status during shutdown"
    );
}

pub(super) const fn is_restartable_transport_error(err: &PluginError) -> bool {
    matches!(
        err,
        PluginError::Closed
            | PluginError::Io(_)
            | PluginError::Serialize(_)
            | PluginError::Protocol(_)
    )
}

pub(super) fn lifecycle_timeout(timeout: Option<Duration>) -> Duration {
    timeout.unwrap_or(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS))
}
