//! Provider authentication CLI subcommands and interactive TUI `/login` execution.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use clap::{Args, Subcommand};
use ox_core::agent::CancellationToken;
use ox_core::client::{
    ResolvedAuthProvider, format_auth_account, format_auth_login_summary, resolve_auth_provider,
};
use ox_core::config::LoadedConfig;
use ox_core::plugin::{
    AUTH_CHALLENGE_NOTICE_KEY, AuthAccountParams, AuthChallengeParams, AuthLoginParams,
    AuthLoginResult, AuthLogoutResult, AuthStatusResult, HOST_METHOD_LOG, HOST_METHOD_NOTICE,
    HostCallback, HostNoticeParams, METHOD_AUTH_CHALLENGE, PluginClient, PluginConfig,
    PluginNoticeEvent, PluginNoticeSeverity, RpcError,
};
use ox_core::subagent::ConfigModelResolver;
use ox_core::trust::TrustDecision;
use ox_sys::sync::lock_unpoisoned;
use ox_tui::{AuthLoginExecutor, AuthLoginRequest};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::runtime::{
    resolve_config_source, resolve_default_config_path, resolve_workdir, wait_for_shutdown_signal,
};
use crate::workspace::{
    PluginDiscoveryContext, ProcessPluginDiscoveryEnv, format_auth_challenge_notice,
    merge_inline_plugin_tables, resolve_effective_plugins_with_ctx, resolve_workspace_trust,
};

/// Flags and action for `ox auth`.
#[derive(Debug, Args)]
pub(crate) struct AuthArgs {
    /// Provider authentication action.
    #[command(subcommand)]
    pub(crate) action: AuthCommand,
    /// Path to an `ox` TOML configuration file (populated from the top-level `--config` flag).
    #[arg(skip)]
    pub(crate) config: Option<PathBuf>,
    /// Working directory used to resolve configuration and plugin discovery.
    #[arg(short = 'C', long, global = true)]
    pub(crate) cwd: Option<PathBuf>,
}

/// Subcommands for `ox auth`.
#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommand {
    /// Authenticate a configured provider via its auth plugin.
    Login {
        /// Configured provider name from `[providers.<name>]`.
        provider: Option<String>,
        /// Use the headless device-code flow instead of the local browser callback.
        #[arg(long)]
        device: bool,
        /// Do not automatically open a local browser window.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show stored authentication status for a configured provider.
    Status {
        /// Configured provider name from `[providers.<name>]`.
        provider: Option<String>,
    },
    /// Clear stored credentials for a configured provider.
    Logout {
        /// Configured provider name from `[providers.<name>]`.
        provider: Option<String>,
    },
}

impl AuthCommand {
    fn requested_provider(&self) -> Option<&str> {
        match self {
            Self::Login { provider, .. }
            | Self::Status { provider }
            | Self::Logout { provider } => provider.as_deref(),
        }
    }
}

/// Executes `ox auth`.
pub(crate) async fn run_auth_command(
    args: AuthArgs,
    stdout: impl Write,
    stderr: impl Write + Send + 'static,
) -> Result<()> {
    let workdir = resolve_workdir(args.cwd)?;
    let trust = resolve_workspace_trust(&workdir, false);
    let loaded = load_auth_config(
        args.config.as_deref(),
        resolve_default_config_path().as_deref(),
    )?;
    let resolved = resolve_auth_provider_from_config(&loaded, args.action.requested_provider())?;
    let plugin_cfg =
        resolve_auth_plugin_config_from_loaded(&loaded, &resolved.plugin_name, &workdir, trust)?;
    execute_auth_action(&plugin_cfg, &resolved, &args.action, stdout, stderr).await
}

/// Resolves and spawns a single `provider_auth` plugin by name for one-shot commands.
pub(crate) async fn spawn_auth_plugin_for_name(
    plugin_name: &str,
    configured_plugins: &[PluginConfig],
    workdir: &Path,
    trust: TrustDecision,
    stderr: impl Write + Send + 'static,
) -> Result<Arc<PluginClient>> {
    let env = ProcessPluginDiscoveryEnv::from_process();
    let referenced = [plugin_name.to_owned()];
    let ctx = env.context(workdir, trust, &referenced);
    let plugin_cfg = resolve_auth_plugin_config(plugin_name, configured_plugins, &ctx)?;
    spawn_verified_auth_plugin(&plugin_cfg, plugin_name, stderr).await
}

pub(crate) fn resolve_auth_provider_from_config(
    loaded: &LoadedConfig,
    requested_provider: Option<&str>,
) -> Result<ResolvedAuthProvider> {
    resolve_auth_provider_for_model(loaded, None, requested_provider)
}

fn resolve_auth_provider_for_model(
    loaded: &LoadedConfig,
    active_model_key: Option<&str>,
    requested_provider: Option<&str>,
) -> Result<ResolvedAuthProvider> {
    let preferred_provider = active_model_key
        .and_then(|model_key| loaded.config.models.get(model_key))
        .or_else(|| {
            loaded
                .config
                .default_model
                .as_deref()
                .and_then(|model_key| loaded.config.models.get(model_key))
        })
        .map(|model_cfg| model_cfg.provider.as_str());
    resolve_auth_provider(
        &loaded.config.providers,
        preferred_provider,
        requested_provider,
    )
    .map_err(anyhow::Error::msg)
}

fn load_auth_config(
    explicit_config: Option<&Path>,
    default_config_path: Option<&Path>,
) -> Result<LoadedConfig> {
    let source = resolve_config_source(
        explicit_config.map(Path::to_path_buf),
        default_config_path.map(Path::to_path_buf),
    )
    .ok_or_else(|| {
        anyhow!(
            "no configuration file found. Pass --config <path> or create ~/.config/ox/config.toml."
        )
    })?;
    let path = source.path().display();
    source
        .load()
        .with_context(|| format!("failed to load configuration from {path}"))
}

fn resolve_auth_plugin_config_from_loaded(
    loaded: &LoadedConfig,
    plugin_name: &str,
    workdir: &Path,
    trust: TrustDecision,
) -> Result<PluginConfig> {
    let env = ProcessPluginDiscoveryEnv::from_process();
    let referenced = [plugin_name.to_owned()];
    let ctx = env.context(workdir, trust, &referenced);
    let configured = merge_inline_plugin_tables(
        &loaded.config.plugins,
        &loaded.config.mcp,
        &loaded.config.guard,
    )?;
    resolve_auth_plugin_config(plugin_name, &configured, &ctx)
}

fn resolve_auth_plugin_config(
    plugin_name: &str,
    configured: &[PluginConfig],
    ctx: &PluginDiscoveryContext<'_>,
) -> Result<PluginConfig> {
    let effective = resolve_effective_plugins_with_ctx(configured, ctx);
    effective
        .into_iter()
        .find(|entry| entry.name == plugin_name)
        .ok_or_else(|| {
            anyhow!("auth plugin `{plugin_name}` binary not found or disabled in configuration")
        })
}

async fn spawn_verified_auth_plugin(
    plugin_cfg: &PluginConfig,
    plugin_name: &str,
    stderr: impl Write + Send + 'static,
) -> Result<Arc<PluginClient>> {
    let callback: Arc<dyn HostCallback> = Arc::new(CliAuthHostCallback {
        stderr: Mutex::new(stderr),
    });
    spawn_verified_auth_plugin_with_callback(plugin_cfg, plugin_name, callback).await
}

async fn spawn_verified_auth_plugin_with_callback(
    plugin_cfg: &PluginConfig,
    plugin_name: &str,
    callback: Arc<dyn HostCallback>,
) -> Result<Arc<PluginClient>> {
    let client = PluginClient::spawn(plugin_cfg, None, callback, None)
        .await
        .with_context(|| format!("failed to start auth plugin `{plugin_name}`"))?;
    if !client.negotiated_protocol().capabilities.provider_auth {
        _ = client.shutdown().await;
        bail!("plugin `{plugin_name}` does not advertise `provider_auth` capability");
    }
    Ok(Arc::new(client))
}

/// Standalone session context for [`WorkspaceAuthLoginExecutor`].
pub(crate) struct StandaloneAuthContext {
    pub(crate) trust: TrustDecision,
    pub(crate) model_resolver: Arc<ConfigModelResolver>,
    pub(crate) active_plugins: Arc<Mutex<Vec<Arc<PluginClient>>>>,
}

/// Interactive TUI `/login` executor shared across standalone and daemon-attached sessions.
pub(crate) struct WorkspaceAuthLoginExecutor {
    explicit_config: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    workdir: PathBuf,
    notice_tx: mpsc::UnboundedSender<PluginNoticeEvent>,
    standalone: Option<StandaloneAuthContext>,
}

impl WorkspaceAuthLoginExecutor {
    pub(crate) fn for_standalone(
        explicit_config: Option<PathBuf>,
        default_config_path: Option<PathBuf>,
        workdir: PathBuf,
        notice_tx: mpsc::UnboundedSender<PluginNoticeEvent>,
        standalone: StandaloneAuthContext,
    ) -> Self {
        Self {
            explicit_config,
            default_config_path,
            workdir,
            notice_tx,
            standalone: Some(standalone),
        }
    }

    pub(crate) fn for_daemon(
        explicit_config: Option<PathBuf>,
        default_config_path: Option<PathBuf>,
        workdir: PathBuf,
        notice_tx: mpsc::UnboundedSender<PluginNoticeEvent>,
    ) -> Self {
        Self {
            explicit_config,
            default_config_path,
            workdir,
            notice_tx,
            standalone: None,
        }
    }

    fn find_running_plugin(&self, plugin_name: &str) -> Option<Arc<PluginClient>> {
        let standalone = self.standalone.as_ref()?;
        if let Some(client) = standalone
            .model_resolver
            .auth_registry()
            .and_then(|registry| registry.get(plugin_name))
        {
            return Some(client);
        }
        lock_unpoisoned(&standalone.active_plugins)
            .iter()
            .find(|client| client.name() == plugin_name)
            .cloned()
    }
}

#[async_trait]
impl AuthLoginExecutor for WorkspaceAuthLoginExecutor {
    fn resolve_target(
        &self,
        active_model_key: Option<&str>,
        requested_provider: Option<&str>,
    ) -> std::result::Result<ResolvedAuthProvider, String> {
        if let Some(standalone) = &self.standalone {
            let preferred = standalone.model_resolver.active_provider_alias();
            resolve_auth_provider(
                standalone.model_resolver.providers(),
                preferred.as_deref(),
                requested_provider,
            )
        } else {
            let loaded = load_auth_config(
                self.explicit_config.as_deref(),
                self.default_config_path.as_deref(),
            )
            .map_err(|err| format!("{err:#}"))?;
            resolve_auth_provider_for_model(&loaded, active_model_key, requested_provider)
                .map_err(|err| format!("{err:#}"))
        }
    }

    async fn login(
        &self,
        target: ResolvedAuthProvider,
        request: AuthLoginRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<AuthLoginResult, String> {
        let params = AuthLoginParams {
            provider: Some(target.provider_name.clone()),
            account: target.account.clone(),
            method: request.device.then(|| "device".to_owned()),
            no_browser: request.no_browser,
        };
        let plugin_name = &target.plugin_name;

        if let Some(client) = self.find_running_plugin(plugin_name) {
            if !client.negotiated_protocol().capabilities.provider_auth {
                return Err(format!(
                    "plugin `{plugin_name}` does not advertise `provider_auth` capability"
                ));
            }
            return client
                .auth_login_cancellable(&params, Some(&cancel))
                .await
                .map_err(|err| err.to_string());
        }

        let loaded = load_auth_config(
            self.explicit_config.as_deref(),
            self.default_config_path.as_deref(),
        )
        .map_err(|err| format!("{err:#}"))?;
        let trust = self.standalone.as_ref().map_or_else(
            || resolve_workspace_trust(&self.workdir, false),
            |standalone| standalone.trust,
        );
        let plugin_cfg =
            resolve_auth_plugin_config_from_loaded(&loaded, plugin_name, &self.workdir, trust)
                .map_err(|err| format!("{err:#}"))?;

        let callback: Arc<dyn HostCallback> = Arc::new(TuiAuthHostCallback {
            plugin_name: plugin_name.clone(),
            notice_tx: self.notice_tx.clone(),
            cancel: cancel.clone(),
        });
        let client = spawn_verified_auth_plugin_with_callback(&plugin_cfg, plugin_name, callback)
            .await
            .map_err(|err| format!("{err:#}"))?;
        if cancel.is_cancelled() {
            _ = client.shutdown().await;
            return Err("cancelled".to_owned());
        }
        let result = client
            .auth_login_cancellable(&params, Some(&cancel))
            .await
            .map_err(|err| err.to_string());
        _ = client.shutdown().await;
        result
    }
}

struct TuiAuthHostCallback {
    plugin_name: String,
    notice_tx: mpsc::UnboundedSender<PluginNoticeEvent>,
    cancel: CancellationToken,
}

impl TuiAuthHostCallback {
    fn send_notice(&self, params: HostNoticeParams) {
        if self.cancel.is_cancelled() {
            return;
        }
        _ = self.notice_tx.send(PluginNoticeEvent {
            plugin_name: self.plugin_name.clone(),
            params,
        });
    }

    fn forward_raw_notice(&self, params: Value) {
        if let Ok(notice) = serde_json::from_value::<HostNoticeParams>(params) {
            self.send_notice(notice);
        }
    }
}

#[async_trait]
impl HostCallback for TuiAuthHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            HOST_METHOD_LOG => Ok(json!({})),
            HOST_METHOD_NOTICE => {
                self.forward_raw_notice(params);
                Ok(json!({}))
            }
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        match method {
            METHOD_AUTH_CHALLENGE => {
                if let Ok(challenge) = serde_json::from_value::<AuthChallengeParams>(params) {
                    let message = format_auth_challenge_notice(&challenge);
                    self.send_notice(HostNoticeParams {
                        key: AUTH_CHALLENGE_NOTICE_KEY.to_owned(),
                        message: Some(message),
                        started_at_ms: None,
                        severity: PluginNoticeSeverity::Accent,
                        session_id: None,
                    });
                }
            }
            HOST_METHOD_NOTICE => self.forward_raw_notice(params),
            _ => {}
        }
    }
}

async fn execute_auth_action(
    plugin_cfg: &PluginConfig,
    resolved: &ResolvedAuthProvider,
    action: &AuthCommand,
    mut stdout: impl Write,
    stderr: impl Write + Send + 'static,
) -> Result<()> {
    let client = spawn_verified_auth_plugin(plugin_cfg, &resolved.plugin_name, stderr).await?;
    let provider_name = &resolved.provider_name;

    let result = match action {
        AuthCommand::Login {
            device, no_browser, ..
        } => {
            let params = AuthLoginParams {
                provider: Some(resolved.provider_name.clone()),
                account: resolved.account.clone(),
                method: device.then(|| "device".to_owned()),
                no_browser: *no_browser,
            };
            let cancel = CancellationToken::new();
            let signal_cancel = cancel.clone();
            let signal_task = tokio::spawn(async move {
                wait_for_shutdown_signal().await;
                signal_cancel.cancel();
            });
            let login_res = client.auth_login_cancellable(&params, Some(&cancel)).await;
            signal_task.abort();
            match login_res {
                Ok(res) => write_login_result(&mut stdout, resolved, &res),
                Err(err) => Err(err).with_context(|| {
                    format!("authentication failed for provider `{provider_name}`")
                }),
            }
        }

        AuthCommand::Status { .. } => {
            let params = AuthAccountParams {
                provider: Some(resolved.provider_name.clone()),
                account: resolved.account.clone(),
            };
            match client.auth_status(&params).await {
                Ok(res) => write_status_result(&mut stdout, resolved, &res),
                Err(err) => Err(err).with_context(|| {
                    format!("failed to query authentication status for provider `{provider_name}`")
                }),
            }
        }

        AuthCommand::Logout { .. } => {
            let params = AuthAccountParams {
                provider: Some(resolved.provider_name.clone()),
                account: resolved.account.clone(),
            };
            match client.auth_logout(&params).await {
                Ok(res) => write_logout_result(&mut stdout, resolved, &res),
                Err(err) => Err(err)
                    .with_context(|| format!("failed to log out of provider `{provider_name}`")),
            }
        }
    };

    _ = client.shutdown().await;
    result
}

struct CliAuthHostCallback<W> {
    stderr: Mutex<W>,
}

impl<W: Write> CliAuthHostCallback<W> {
    fn write_line(&self, line: &str) {
        let mut stderr = lock_unpoisoned(&self.stderr);
        _ = writeln!(stderr, "{line}");
        _ = stderr.flush();
    }

    fn write_notice(&self, params: Value) {
        if let Ok(notice) = serde_json::from_value::<HostNoticeParams>(params)
            && let Some(msg) = notice.message.as_deref().map(str::trim)
            && !msg.is_empty()
        {
            self.write_line(msg);
        }
    }
}

#[async_trait]
impl<W: Write + Send + 'static> HostCallback for CliAuthHostCallback<W> {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            HOST_METHOD_LOG => Ok(json!({})),
            HOST_METHOD_NOTICE => {
                self.write_notice(params);
                Ok(json!({}))
            }
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        match method {
            METHOD_AUTH_CHALLENGE => {
                if let Ok(challenge) = serde_json::from_value::<AuthChallengeParams>(params) {
                    self.write_line(&format_auth_challenge_notice(&challenge));
                }
            }
            HOST_METHOD_NOTICE => self.write_notice(params),
            _ => {}
        }
    }
}

fn write_login_result(
    stdout: &mut impl Write,
    resolved: &ResolvedAuthProvider,
    res: &AuthLoginResult,
) -> Result<()> {
    let provider_name = &resolved.provider_name;
    if !res.authenticated {
        let detail = res
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("authentication did not complete");
        bail!("provider `{provider_name}` is not authenticated: {detail}");
    }

    let expiry = res.expires_at.map(format_expiry);
    let line = format_auth_login_summary(provider_name, res, expiry.as_deref());
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

fn write_status_result(
    stdout: &mut impl Write,
    resolved: &ResolvedAuthProvider,
    res: &AuthStatusResult,
) -> Result<()> {
    let provider_name = &resolved.provider_name;
    let plugin_name = &resolved.plugin_name;
    let status = if res.authenticated {
        "authenticated"
    } else {
        "not authenticated"
    };
    writeln!(stdout, "Provider: {provider_name} (plugin: {plugin_name})")?;
    writeln!(stdout, "Status: {status}")?;
    if let Some(account) =
        format_auth_account(res.account_label.as_deref(), res.account_id.as_deref())
    {
        writeln!(stdout, "Account: {account}")?;
    }
    if let Some(expires_at) = res.expires_at {
        let expiry = format_expiry(expires_at);
        writeln!(stdout, "Expires: {expiry}")?;
    }
    if let Some(detail) = res
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        writeln!(stdout, "Detail: {detail}")?;
    }
    stdout.flush()?;
    Ok(())
}

fn write_logout_result(
    stdout: &mut impl Write,
    resolved: &ResolvedAuthProvider,
    res: &AuthLogoutResult,
) -> Result<()> {
    let provider_name = &resolved.provider_name;
    if let Some(msg) = res
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        writeln!(stdout, "{msg}")?;
    } else if res.logged_out {
        writeln!(stdout, "Logged out of provider `{provider_name}`.")?;
    } else {
        writeln!(
            stdout,
            "No stored credentials found for provider `{provider_name}`."
        )?;
    }
    stdout.flush()?;
    Ok(())
}

fn format_expiry(expires_at: i64) -> String {
    jiff::Timestamp::from_second(expires_at)
        .map_or_else(|_| expires_at.to_string(), |ts| ts.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use indoc::formatdoc;
    use ox_core::agent::CancellationToken;
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{AuthPluginRegistry, ResolvedAuthProvider, Wire};
    use ox_core::config::{Config, LoadedConfig, ModelConfig, ProviderConfig, ProviderWire};
    use ox_core::plugin::{
        AUTH_CHALLENGE_NOTICE_KEY, AuthChallengeParams, HostCallback as _, METHOD_AUTH_CHALLENGE,
        NoopHostCallback, PluginClient, PluginConfig, PluginNoticeSeverity,
    };
    use ox_core::subagent::{ConfigModelResolver, ModelResolution, ResolvedModelTarget};
    use ox_core::test_support::{ScriptedWire, TEST_MODEL};
    use ox_core::trust::TrustDecision;
    use ox_tui::{AuthLoginExecutor as _, AuthLoginRequest};
    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::{
        AuthCommand, StandaloneAuthContext, TuiAuthHostCallback, WorkspaceAuthLoginExecutor,
        execute_auth_action, resolve_auth_provider_for_model, resolve_auth_provider_from_config,
    };

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock buf").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn provider_with_auth(auth_plugin: Option<&str>, auth_account: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            wire: ProviderWire::OpenAi,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_plugin: auth_plugin.map(str::to_owned),
            auth_account: auth_account.map(str::to_owned),
            auth_command: None,
            extra_headers: BTreeMap::new(),
            wire_hints: ox_core::config::ProviderWireHints::default(),
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            proxy_url: None,
            proxy_url_file: None,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        }
    }

    fn model_for_provider(provider: &str) -> ModelConfig {
        ModelConfig {
            provider: provider.to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            max_output_tokens: None,
            context_window: None,
            pricing: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        }
    }

    fn loaded_with(
        providers: BTreeMap<String, ProviderConfig>,
        models: BTreeMap<String, ModelConfig>,
        default_model: Option<&str>,
    ) -> LoadedConfig {
        LoadedConfig {
            config: Config {
                default_model: default_model.map(str::to_owned),
                providers,
                models,
                ..Config::default()
            },
            has_user_config: true,
            ..LoadedConfig::default()
        }
    }

    fn mock_auth_plugin_config(args: &[&str]) -> PluginConfig {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_auth_plugin.sh");
        let mut command = vec![script.to_string_lossy().into_owned()];
        command.extend(args.iter().map(|arg| (*arg).to_owned()));
        PluginConfig {
            name: "auth-mock".to_owned(),
            command,
            enabled: Some(true),
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }

    #[test]
    fn resolve_auth_provider_handles_explicit_default_single_ambiguous_and_missing() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "openai-sub".to_owned(),
            provider_with_auth(Some("auth-openai"), Some("work")),
        );
        providers.insert("plain".to_owned(), provider_with_auth(None, None));
        let models = BTreeMap::from([
            ("default".to_owned(), model_for_provider("openai-sub")),
            ("plain-model".to_owned(), model_for_provider("plain")),
        ]);
        let loaded = loaded_with(providers.clone(), models.clone(), Some("default"));

        assert_eq!(
            resolve_auth_provider_from_config(&loaded, Some("openai-sub")).expect("explicit"),
            ResolvedAuthProvider {
                provider_name: "openai-sub".to_owned(),
                plugin_name: "auth-openai".to_owned(),
                account: Some("work".to_owned()),
            }
        );

        let err = resolve_auth_provider_from_config(&loaded, Some("plain"))
            .expect_err("missing auth_plugin");
        assert!(err.to_string().contains("does not configure `auth_plugin`"));

        let err = resolve_auth_provider_from_config(&loaded, Some("unknown"))
            .expect_err("unknown provider");
        assert!(err.to_string().contains("not found"));

        assert_eq!(
            resolve_auth_provider_from_config(&loaded, None)
                .expect("default model")
                .provider_name,
            "openai-sub"
        );

        let single = loaded_with(providers.clone(), BTreeMap::new(), None);
        assert_eq!(
            resolve_auth_provider_from_config(&single, None)
                .expect("single auth provider")
                .provider_name,
            "openai-sub"
        );

        let mut multi = providers;
        multi.insert(
            "openai-personal".to_owned(),
            provider_with_auth(Some("auth-openai"), Some("personal")),
        );

        let preferred_among_multi = loaded_with(multi.clone(), models.clone(), Some("default"));
        assert_eq!(
            resolve_auth_provider_from_config(&preferred_among_multi, None)
                .expect("preferred provider wins among multiple auth providers")
                .provider_name,
            "openai-sub"
        );

        let non_auth_default_among_multi = loaded_with(multi.clone(), models, Some("plain-model"));
        let err = resolve_auth_provider_from_config(&non_auth_default_among_multi, None)
            .expect_err("non-auth default among multiple auth providers must fail");
        assert!(err.to_string().contains("multiple providers"));
        assert!(err.to_string().contains("openai-personal"));
        assert!(err.to_string().contains("openai-sub"));

        let ambiguous = loaded_with(multi, BTreeMap::new(), None);
        let err = resolve_auth_provider_from_config(&ambiguous, None).expect_err("ambiguous");
        assert!(err.to_string().contains("multiple providers"));

        let none = loaded_with(
            BTreeMap::from([("plain".to_owned(), provider_with_auth(None, None))]),
            BTreeMap::new(),
            None,
        );
        let err = resolve_auth_provider_from_config(&none, None).expect_err("none configured");
        assert!(
            err.to_string()
                .contains("no provider configures `auth_plugin`")
        );
    }

    #[tokio::test]
    async fn execute_auth_action_round_trips_login_challenge_status_and_logout() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join("rpc.log");
        let log_arg = log_path.to_string_lossy().into_owned();
        let plugin_cfg = mock_auth_plugin_config(&["--log", &log_arg]);
        let resolved = ResolvedAuthProvider {
            provider_name: "openai-sub".to_owned(),
            plugin_name: "auth-mock".to_owned(),
            account: Some("work".to_owned()),
        };

        let mut login_out = Vec::new();
        let login_err_buf = Arc::new(Mutex::new(Vec::new()));
        execute_auth_action(
            &plugin_cfg,
            &resolved,
            &AuthCommand::Login {
                provider: Some("openai-sub".to_owned()),
                device: true,
                no_browser: true,
            },
            &mut login_out,
            SharedBuf(Arc::clone(&login_err_buf)),
        )
        .await
        .expect("login succeeds");
        let login_stdout = String::from_utf8(login_out).expect("utf8 stdout");
        let login_stderr =
            String::from_utf8(login_err_buf.lock().expect("lock").clone()).expect("utf8 stderr");
        assert!(login_stdout.contains("Authenticated provider `openai-sub`"));
        assert!(login_stdout.contains("alice@example.test (acct_42)"));
        assert!(login_stdout.contains("2026-12-27T16:00:00Z"));
        assert!(login_stderr.contains("https://auth.example.test/device"));
        assert!(login_stderr.contains("TEST-1234"));

        let rpc_log = std::fs::read_to_string(&log_path).expect("read rpc log");
        let login_req: Value = rpc_log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|req| req["method"] == "auth/login")
            .expect("recorded auth/login request");
        assert_eq!(login_req["params"]["provider"], "openai-sub");
        assert_eq!(login_req["params"]["account"], "work");
        assert_eq!(login_req["params"]["method"], "device");
        assert_eq!(login_req["params"]["no_browser"], true);

        let mut status_out = Vec::new();
        execute_auth_action(
            &plugin_cfg,
            &resolved,
            &AuthCommand::Status {
                provider: Some("openai-sub".to_owned()),
            },
            &mut status_out,
            std::io::sink(),
        )
        .await
        .expect("status succeeds");
        let status_stdout = String::from_utf8(status_out).expect("utf8 status");
        assert!(status_stdout.contains("Provider: openai-sub (plugin: auth-mock)"));
        assert!(status_stdout.contains("Status: authenticated"));
        assert!(status_stdout.contains("Account: alice@example.test (acct_42)"));
        assert!(status_stdout.contains("Detail: active subscription"));

        let mut logout_out = Vec::new();
        execute_auth_action(
            &plugin_cfg,
            &resolved,
            &AuthCommand::Logout {
                provider: Some("openai-sub".to_owned()),
            },
            &mut logout_out,
            std::io::sink(),
        )
        .await
        .expect("logout succeeds");
        let logout_stdout = String::from_utf8(logout_out).expect("utf8 logout");
        assert_eq!(logout_stdout, "Cleared credentials for auth-mock.\n");
    }

    #[tokio::test]
    async fn execute_auth_action_handles_missing_capability_unauthenticated_and_no_credentials() {
        let resolved = ResolvedAuthProvider {
            provider_name: "openai-sub".to_owned(),
            plugin_name: "auth-mock".to_owned(),
            account: None,
        };

        let no_cap_cfg = mock_auth_plugin_config(&["--mode", "no-cap"]);
        let err = execute_auth_action(
            &no_cap_cfg,
            &resolved,
            &AuthCommand::Status { provider: None },
            Vec::new(),
            std::io::sink(),
        )
        .await
        .expect_err("missing provider_auth capability must fail");
        assert!(err.to_string().contains("provider_auth"));

        let unauth_cfg = mock_auth_plugin_config(&["--mode", "unauthenticated"]);
        let err = execute_auth_action(
            &unauth_cfg,
            &resolved,
            &AuthCommand::Login {
                provider: None,
                device: false,
                no_browser: false,
            },
            Vec::new(),
            std::io::sink(),
        )
        .await
        .expect_err("authenticated=false must fail");
        assert!(err.to_string().contains("user declined"));

        let no_credentials_cfg = mock_auth_plugin_config(&["--mode", "no-credentials"]);
        let mut logout_out = Vec::new();
        execute_auth_action(
            &no_credentials_cfg,
            &resolved,
            &AuthCommand::Logout { provider: None },
            &mut logout_out,
            std::io::sink(),
        )
        .await
        .expect("logged_out=false succeeds with default notice");
        assert_eq!(
            String::from_utf8(logout_out).expect("utf8"),
            "No stored credentials found for provider `openai-sub`.\n"
        );
    }

    fn standalone_resolver(registry: AuthPluginRegistry) -> Arc<ConfigModelResolver> {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai-sub".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        };
        let providers = BTreeMap::from([(
            "openai-sub".to_owned(),
            provider_with_auth(Some("auth-mock"), Some("work")),
        )]);
        Arc::new(
            ConfigModelResolver::new(
                wire,
                Some("openai-sub".to_owned()),
                default_target,
                providers,
                BTreeMap::new(),
                BTreeMap::new(),
                ModelCatalog::default(),
            )
            .with_auth_registry(registry),
        )
    }

    #[test]
    fn resolve_auth_provider_for_model_prefers_active_model_key_over_default() {
        let providers = BTreeMap::from([
            (
                "openai-work".to_owned(),
                provider_with_auth(Some("auth-openai"), Some("work")),
            ),
            (
                "openai-personal".to_owned(),
                provider_with_auth(Some("auth-openai"), Some("personal")),
            ),
        ]);
        let models = BTreeMap::from([
            ("work-model".to_owned(), model_for_provider("openai-work")),
            (
                "personal-model".to_owned(),
                model_for_provider("openai-personal"),
            ),
        ]);
        let loaded = loaded_with(providers, models, Some("work-model"));

        assert_eq!(
            resolve_auth_provider_for_model(&loaded, Some("personal-model"), None)
                .expect("active model key overrides default_model")
                .provider_name,
            "openai-personal"
        );
        assert_eq!(
            resolve_auth_provider_for_model(&loaded, None, None)
                .expect("None falls back to default_model")
                .provider_name,
            "openai-work"
        );
        assert_eq!(
            resolve_auth_provider_for_model(&loaded, Some("unknown-model"), None)
                .expect("unknown model key falls back to default_model")
                .provider_name,
            "openai-work"
        );
    }

    #[tokio::test]
    async fn workspace_auth_login_executor_runs_short_lived_plugin_and_forwards_challenges() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join("rpc.log");
        let script_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_auth_plugin.sh");
        let script = script_path.display();
        let log = log_path.display();
        let cfg_path = dir.path().join("config.toml");
        let cfg = formatdoc! {r#"
            default_model = "sub"

            [providers.openai-sub]
            wire = "openai"
            auth_plugin = "auth-mock"
            auth_account = "work"

            [models.sub]
            provider = "openai-sub"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "auth-mock"
            command = ["{script}", "--log", "{log}"]
            enabled = true
        "#};
        std::fs::write(&cfg_path, cfg).expect("write config.toml");

        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
        let executor = WorkspaceAuthLoginExecutor::for_daemon(
            Some(cfg_path),
            None,
            dir.path().to_path_buf(),
            notice_tx,
        );

        let target = executor
            .resolve_target(Some("sub"), None)
            .expect("resolve target from daemon config");
        assert_eq!(target.provider_name, "openai-sub");
        assert_eq!(target.plugin_name, "auth-mock");
        assert_eq!(target.account.as_deref(), Some("work"));

        let res = executor
            .login(
                target,
                AuthLoginRequest {
                    device: true,
                    no_browser: true,
                },
                CancellationToken::new(),
            )
            .await
            .expect("daemon-mode login succeeds");
        assert!(res.authenticated);
        assert_eq!(res.account_label.as_deref(), Some("alice@example.test"));

        let notice = notice_rx
            .try_recv()
            .expect("forwarded auth/challenge notice");
        assert_eq!(notice.plugin_name, "auth-mock");
        assert_eq!(notice.params.key, AUTH_CHALLENGE_NOTICE_KEY);
        assert_eq!(notice.params.severity, PluginNoticeSeverity::Accent);
        let msg = notice.params.message.as_deref().unwrap_or("");
        assert!(msg.contains("https://auth.example.test/device"));
        assert!(msg.contains("TEST-1234"));

        let rpc_log = std::fs::read_to_string(&log_path).expect("read rpc log");
        let requests: Vec<Value> = rpc_log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        let login_req = requests
            .iter()
            .find(|req| req["method"] == "auth/login")
            .expect("recorded auth/login request");
        assert_eq!(login_req["params"]["provider"], "openai-sub");
        assert_eq!(login_req["params"]["account"], "work");
        assert_eq!(login_req["params"]["method"], "device");
        assert_eq!(login_req["params"]["no_browser"], true);
        assert!(
            requests.iter().any(|req| req["method"] == "shutdown"),
            "short-lived auth plugin must be shut down cleanly"
        );
    }

    #[tokio::test]
    async fn workspace_auth_login_executor_pre_cancelled_shuts_down_and_suppresses_notices() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join("rpc.log");
        let script_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_auth_plugin.sh");
        let script = script_path.display();
        let log = log_path.display();
        let cfg_path = dir.path().join("config.toml");
        let cfg = formatdoc! {r#"
            default_model = "sub"

            [providers.openai-sub]
            wire = "openai"
            auth_plugin = "auth-mock"

            [models.sub]
            provider = "openai-sub"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "auth-mock"
            command = ["{script}", "--log", "{log}"]
            enabled = true
        "#};
        std::fs::write(&cfg_path, cfg).expect("write config.toml");

        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let callback = TuiAuthHostCallback {
            plugin_name: "auth-mock".to_owned(),
            notice_tx: notice_tx.clone(),
            cancel: cancel.clone(),
        };
        callback
            .handle_notification(
                METHOD_AUTH_CHALLENGE,
                serde_json::to_value(AuthChallengeParams {
                    verification_url: Some("https://auth.example.test/device".to_owned()),
                    user_code: Some("SUPPRESSED".to_owned()),
                    message: String::new(),
                    expires_in_secs: None,
                })
                .expect("serialize challenge"),
            )
            .await;
        assert!(
            notice_rx.try_recv().is_err(),
            "cancelled callback must suppress challenge notices"
        );

        let executor = WorkspaceAuthLoginExecutor::for_daemon(
            Some(cfg_path),
            None,
            dir.path().to_path_buf(),
            notice_tx,
        );
        let target = executor
            .resolve_target(Some("sub"), None)
            .expect("resolve target");
        let err = executor
            .login(
                target,
                AuthLoginRequest {
                    device: false,
                    no_browser: true,
                },
                cancel,
            )
            .await
            .expect_err("cancelled login must fail");
        assert_eq!(err, "cancelled");

        let rpc_log = std::fs::read_to_string(&log_path).expect("read rpc log");
        assert!(
            rpc_log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|req| req["method"] == "shutdown"),
            "cancelled short-lived plugin must still shut down cleanly"
        );
    }

    #[tokio::test]
    async fn workspace_auth_login_executor_standalone_reuses_and_rejects_non_auth() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join("reuse.log");
        let log_arg = log_path.to_string_lossy().into_owned();
        let running_client = Arc::new(
            PluginClient::spawn(
                &mock_auth_plugin_config(&["--log", &log_arg]),
                None,
                Arc::new(NoopHostCallback),
                None,
            )
            .await
            .expect("spawn running auth plugin"),
        );
        let registry = AuthPluginRegistry::new();
        registry.sync_from_clients(std::slice::from_ref(&running_client));

        let resolver = standalone_resolver(registry.clone());
        let active_plugins = Arc::new(Mutex::new(vec![Arc::clone(&running_client)]));
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
        let executor = WorkspaceAuthLoginExecutor::for_standalone(
            None,
            None,
            dir.path().to_path_buf(),
            notice_tx,
            StandaloneAuthContext {
                trust: TrustDecision::Allowed,
                model_resolver: resolver,
                active_plugins: Arc::clone(&active_plugins),
            },
        );
        let target = executor
            .resolve_target(None, None)
            .expect("resolve standalone target");
        let res = executor
            .login(
                target.clone(),
                AuthLoginRequest {
                    device: true,
                    no_browser: true,
                },
                CancellationToken::new(),
            )
            .await
            .expect("reused standalone login succeeds");
        assert!(res.authenticated);
        let reuse_log = std::fs::read_to_string(&log_path).expect("read reuse log");
        assert!(
            !reuse_log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|req| req["method"] == "shutdown"),
            "reused standalone auth plugin must remain running"
        );
        _ = running_client.shutdown().await;

        let non_cap_client = Arc::new(
            PluginClient::spawn(
                &mock_auth_plugin_config(&["--mode", "no-cap"]),
                None,
                Arc::new(NoopHostCallback),
                None,
            )
            .await
            .expect("spawn no-cap plugin"),
        );
        registry.sync_from_clients(&[]);
        *active_plugins.lock().expect("lock active plugins") = vec![Arc::clone(&non_cap_client)];
        let err = executor
            .login(
                target,
                AuthLoginRequest {
                    device: false,
                    no_browser: false,
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("non-auth running plugin must fail");
        assert!(err.contains("provider_auth"));
        _ = non_cap_client.shutdown().await;
    }

    #[tokio::test]
    async fn workspace_auth_login_executor_standalone_spawns_short_lived_fallback() {
        let dir = TempDir::new().expect("tempdir");
        let fallback_log_path = dir.path().join("fallback.log");
        let script_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_auth_plugin.sh");
        let script = script_path.display();
        let fallback_log = fallback_log_path.display();
        let cfg_path = dir.path().join("fallback.toml");
        let cfg = formatdoc! {r#"
            [providers.openai-sub]
            wire = "openai"
            auth_plugin = "auth-mock"

            [[plugins]]
            name = "auth-mock"
            command = ["{script}", "--log", "{fallback_log}"]
            enabled = true
        "#};
        std::fs::write(&cfg_path, cfg).expect("write fallback config");

        let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
        let executor = WorkspaceAuthLoginExecutor::for_standalone(
            Some(cfg_path),
            None,
            dir.path().to_path_buf(),
            notice_tx,
            StandaloneAuthContext {
                trust: TrustDecision::Allowed,
                model_resolver: standalone_resolver(AuthPluginRegistry::new()),
                active_plugins: Arc::new(Mutex::new(Vec::new())),
            },
        );
        let target = executor
            .resolve_target(None, None)
            .expect("resolve standalone target");
        let fallback_res = executor
            .login(
                target,
                AuthLoginRequest {
                    device: false,
                    no_browser: true,
                },
                CancellationToken::new(),
            )
            .await
            .expect("fallback standalone login succeeds");
        assert!(fallback_res.authenticated);
        let fallback_rpc_log =
            std::fs::read_to_string(&fallback_log_path).expect("read fallback log");
        assert!(
            fallback_rpc_log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|req| req["method"] == "shutdown"),
            "fallback short-lived plugin must be shut down cleanly"
        );
    }
}
